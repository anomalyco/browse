//! Isolated/main-world script evaluation, DOM handle adoption, frame element lookup, and JS error parsing.

use std::time::Duration;

use browse_core::{Arg, CallOptions, CloseReason, DocumentId, DriverError, DriverResult, Eval, Evaluated, FrameId, JsError, Realm, Receiver, RemoteRef, Returns, World};
use serde_json::{Value, json};

use crate::{Cdp, CdpError};
use crate::wire::{is_internal_cdp_error, is_missing_frame_cdp_message, map_cdp_error};
use crate::{CdpTabDriver, Shared, str_of};

/// Translates a CDP error for an eval/call command. When `session` is a child OOPIF session (not the root tab),
/// a target detach means the iframe swapped processes or was removed — stale context, not a closed tab.
fn map_eval_error(error: CdpError, session: Option<&str>) -> DriverError {
    match map_cdp_error(error) {
        DriverError::Closed(CloseReason::Detached(_)) if session.is_some() => DriverError::Stale,
        other => other,
    }
}

/// Translates a CDP error from a timed `Runtime.evaluate`. When `awaitPromise` is true and V8's `timeout` terminates
/// execution, `tryCatch.HasCaught()` is false, so V8 routes the empty result into `InjectedScript::addPromiseCallback`
/// and returns `-32603` (`"Internal error"`) instead of `"Execution was terminated"`.
fn map_timed_eval_error(
    error: CdpError,
    session: Option<&str>,
    await_promise: bool,
    elapsed: Duration,
    budget: Duration,
) -> DriverError {
    // Require the call to have run close to its budget (allowing small timer jitter) so an unrelated, immediate
    // `Internal error` is not misreported as a script timeout.
    let min_elapsed = budget.saturating_sub(Duration::from_millis(50).min(budget / 2));
    if await_promise
        && elapsed >= min_elapsed
        && let CdpError::Protocol(ref message) = error
        && is_internal_cdp_error(message)
    {
        return DriverError::Terminated;
    }
    map_eval_error(error, session)
}

pub(crate) fn world_name() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("__b{:x}", (nanos as u64) ^ (std::process::id() as u64).rotate_left(17))
}

/// Separates the attachment a handle came from and its CDP object id in a handle's token.
const ATTACHMENT_MARK: char = '#';

/// A handle's token: the CDP object id, marked with the attachment it came from once the debugger has reattached.
fn tag(attachment: u64, object_id: &str) -> String {
    if attachment == 0 { object_id.to_string() } else { format!("{attachment}{ATTACHMENT_MARK}{object_id}") }
}

/// The attachment a handle's token came from, and its CDP object id.
fn untag(token: &str) -> (u64, &str) {
    if let Some((attachment, object_id)) = token.split_once(ATTACHMENT_MARK)
        && let Ok(attachment) = attachment.parse::<u64>()
    {
        return (attachment, object_id);
    }
    (0, token)
}

impl Shared {
    /// The attachment handles made now belong to.
    pub(crate) fn attachment(&self) -> u64 {
        self.state.lock().unwrap().reattach_generation
    }

    /// A handle for `object_id`, made while `attachment` was current.
    pub(crate) fn remote_ref(attachment: u64, frame: FrameId, world: World, document: DocumentId, object_id: &str) -> RemoteRef {
        RemoteRef::new(frame, world, document, tag(attachment, object_id))
    }

    /// The CDP object id behind `handle`. A handle from before the debugger reattached is stale: Chrome numbers a new
    /// attachment's objects from scratch, so its id may now name another object (browse's helpers id naming an
    /// iframe element made later, say).
    pub(crate) fn object_id<'a>(&self, handle: &'a RemoteRef) -> DriverResult<&'a str> {
        let (attachment, object_id) = untag(handle.token());
        if attachment != self.attachment() {
            return Err(DriverError::Stale);
        }
        Ok(object_id)
    }

    pub(crate) async fn isolated_context(&self, cdp: &dyn Cdp, frame: &FrameId) -> DriverResult<(i64, DocumentId, Option<String>)> {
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
        let created = cdp
            .send(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame.as_str(),
                    "worldName": self.world_name,
                }),
                session.as_deref(),
            )
            .await;
        let created = match created {
            Ok(created) => created,
            // The frame the driver knew is gone (a navigation or reattach it missed): catch up so a retry finds the
            // current one.
            Err(CdpError::Protocol(message)) if session.is_none() && is_missing_frame_cdp_message(&message) => {
                let _ = self.reconcile_frame_tree(cdp).await;
                return Err(DriverError::Stale);
            }
            Err(error) => return Err(map_eval_error(error, session.as_deref())),
        };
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

    fn release_object_in_background(&self, object_id: String, session: Option<String>) {
        let cdp = self.cdp.clone();
        tokio::spawn(browse_core::run_internal(async move {
            let _ = tokio::time::timeout(
                Duration::from_millis(400),
                cdp.send("Runtime.releaseObject", json!({ "objectId": object_id }), session.as_deref()),
            )
            .await;
        }));
    }

    pub(crate) async fn main_world_document_object(&self, cdp: &dyn Cdp, frame: &FrameId) -> DriverResult<(String, DocumentId, Option<String>)> {
        let (ctx, doc, session) = self.isolated_context(cdp, frame).await?;
        let doc_res = cdp
            .send(
                "Runtime.evaluate",
                json!({ "expression": "document", "contextId": ctx, "generatePreview": false }),
                session.as_deref(),
            )
            .await
            .map_err(|e| map_eval_error(e, session.as_deref()))?;
        let iso_id = str_of(&doc_res["result"], "objectId");
        if iso_id.is_empty() {
            return Err(DriverError::Stale);
        }
        let described = cdp
            .send("DOM.describeNode", json!({ "objectId": iso_id }), session.as_deref())
            .await
            .map_err(|e| map_eval_error(e, session.as_deref()));
        self.release_object_in_background(iso_id, session.clone());
        let described = described?;
        let backend = described["node"]["backendNodeId"]
            .as_i64()
            .ok_or_else(|| DriverError::Protocol("Chrome did not describe the frame document".into()))?;
        let resolved = cdp
            .send("DOM.resolveNode", json!({ "backendNodeId": backend }), session.as_deref())
            .await
            .map_err(|e| map_eval_error(e, session.as_deref()))?;
        let object_id = str_of(&resolved["object"], "objectId");
        if object_id.is_empty() {
            return Err(DriverError::Protocol("Chrome could not resolve the frame document in main world".into()));
        }
        Ok((object_id, doc, session))
    }
}

impl CdpTabDriver {
    pub(crate) async fn eval_expression(&self, realm: &Realm, expression: &str, opts: CallOptions) -> Eval {
        self.shared.ensure_page_enabled(self.cdp.as_ref()).await?;
        let return_by_value = opts.returns == Returns::Json;
        let attachment = self.shared.attachment();
        match realm.world {
            World::Isolated => {
                let (ctx, doc, session) = self.shared.isolated_context(self.cdp.as_ref(), &realm.frame).await?;
                let mut params = json!({
                    "expression": expression,
                    "contextId": ctx,
                    "returnByValue": return_by_value,
                    "awaitPromise": opts.await_promise,
                    // Previews walk getters and proxies in the page for data nothing reads.
                    "generatePreview": false,
                });
                if opts.user_activation {
                    params["userGesture"] = json!(true);
                }
                let result = self
                    .cdp
                    .send("Runtime.evaluate", params, session.as_deref())
                    .await
                    .map_err(|e| {
                        let mapped = map_eval_error(e, session.as_deref());
                        if matches!(mapped, DriverError::Stale) {
                            self.shared.invalidate_isolated(&realm.frame);
                        }
                        mapped
                    })?;
                Ok(parse_eval_result(&result, attachment, &realm.frame, World::Isolated, doc, return_by_value))
            }
            World::Main => {
                let (doc_obj, doc, session) = self.shared.main_world_document_object(self.cdp.as_ref(), &realm.frame).await?;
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
                    .cdp
                    .send("Runtime.callFunctionOn", params, session.as_deref())
                    .await
                    .map_err(|e| map_eval_error(e, session.as_deref()));
                self.shared.release_object_in_background(doc_obj, session);
                let result = result?;
                Ok(parse_eval_result(&result, attachment, &realm.frame, World::Main, doc, return_by_value))
            }
        }
    }

    /// Calls `function` via `Runtime.evaluate` when `timeout` is set and no remote object handle is needed, because
    /// CDP only exposes `timeout` on `Runtime.evaluate` (not `Runtime.callFunctionOn`) and `chrome.debugger` rejects
    /// `Runtime.terminateExecution` for extensions.
    pub(crate) async fn call_function_with_timeout(
        &self,
        on: &Receiver,
        function: &str,
        args: &[Arg],
        opts: CallOptions,
        timeout: Option<Duration>,
    ) -> Eval {
        let entered = tokio::time::Instant::now();
        let (Some(timeout), Receiver::Global(realm), Some(expression)) =
            (timeout, on, format_call_expression(function, args))
        else {
            return self.call_function_with_budget(on, function, args, opts, timeout.map(|t| (entered, t))).await;
        };
        self.shared.ensure_page_enabled(self.cdp.as_ref()).await?;
        if entered.elapsed() >= timeout {
            return Err(DriverError::Timeout(timeout));
        }
        let return_by_value = opts.returns == Returns::Json;
        let attachment = self.shared.attachment();
        let (context_id, doc, session) = match realm.world {
            World::Isolated => self.shared.isolated_context(self.cdp.as_ref(), &realm.frame).await?,
            World::Main => {
                // Pin the frame's current main-world context id (including for session roots) from its resolved
                // document handle so a concurrent navigation fails stale instead of running in the replacement
                // document, without enabling the Runtime domain.
                let (doc_obj, doc, session) = self.shared.main_world_document_object(self.cdp.as_ref(), &realm.frame).await?;
                let ctx = context_id_from_object_id(&doc_obj);
                self.shared.release_object_in_background(doc_obj, session.clone());
                let Some(ctx) = ctx else {
                    return Err(DriverError::Protocol(
                        "Chrome returned a main-world document object ID without an execution context ID".into(),
                    ));
                };
                (ctx, doc, session)
            }
        };
        // Recheck the deadline after async setup/document resolution so grace polling cannot dispatch user code
        // after expiry or give it the original, unspent budget.
        let started = tokio::time::Instant::now();
        let remaining = timeout.saturating_sub(started.saturating_duration_since(entered));
        if remaining.is_zero() {
            return Err(DriverError::Timeout(timeout));
        }
        let budget_ms = timeout_ms(remaining);
        let mut params = json!({
            "expression": expression,
            "contextId": context_id,
            "returnByValue": return_by_value,
            "awaitPromise": opts.await_promise,
            // Previews walk getters and proxies in the page for data nothing reads.
            "generatePreview": false,
            "timeout": budget_ms,
        });
        if opts.user_activation {
            params["userGesture"] = json!(true);
        }
        let result = self
            .cdp
            .send("Runtime.evaluate", params, session.as_deref())
            .await
            .map_err(|e| {
                let mapped = map_timed_eval_error(
                    e,
                    session.as_deref(),
                    opts.await_promise,
                    started.elapsed(),
                    Duration::from_millis(budget_ms),
                );
                if matches!(mapped, DriverError::Stale) && realm.world == World::Isolated {
                    self.shared.invalidate_isolated(&realm.frame);
                }
                mapped
            })?;
        Ok(parse_eval_result(&result, attachment, &realm.frame, realm.world, doc, return_by_value))
    }

    pub(crate) async fn call_function(&self, on: &Receiver, function: &str, args: &[Arg], opts: CallOptions) -> Eval {
        self.call_function_with_budget(on, function, args, opts, None).await
    }

    async fn call_function_with_budget(
        &self,
        on: &Receiver,
        function: &str,
        args: &[Arg],
        opts: CallOptions,
        budget: Option<(tokio::time::Instant, Duration)>,
    ) -> Eval {
        self.shared.ensure_page_enabled(self.cdp.as_ref()).await?;
        let return_by_value = opts.returns == Returns::Json;
        let attachment = self.shared.attachment();
        let encoded_args: Vec<Value> = args
            .iter()
            .map(|arg| {
                Ok(match arg {
                    Arg::Json(v) => json!({ "value": v }),
                    Arg::Ref(r) => json!({ "objectId": self.shared.object_id(r)? }),
                    Arg::Undefined => json!({}),
                })
            })
            .collect::<DriverResult<_>>()?;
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

        let (frame, world, doc, session, temp_doc_obj) = match on {
            Receiver::Ref(handle) => {
                params["objectId"] = json!(self.shared.object_id(handle)?);
                let session = self.shared.session_for(&handle.frame);
                (handle.frame.clone(), handle.world, handle.document, session, None)
            }
            Receiver::Global(realm) => match realm.world {
                World::Isolated => {
                    let (ctx, doc, session) = self.shared.isolated_context(self.cdp.as_ref(), &realm.frame).await?;
                    params["executionContextId"] = json!(ctx);
                    (realm.frame.clone(), World::Isolated, doc, session, None)
                }
                World::Main => {
                    let (doc_obj, doc, session) = self.shared.main_world_document_object(self.cdp.as_ref(), &realm.frame).await?;
                    params["objectId"] = json!(doc_obj);
                    (realm.frame.clone(), World::Main, doc, session, Some(doc_obj))
                }
            },
        };

        if let Some((entered, timeout)) = budget
            && entered.elapsed() >= timeout
        {
            if let Some(doc_obj) = temp_doc_obj {
                self.shared.release_object_in_background(doc_obj, session);
            }
            return Err(DriverError::Timeout(timeout));
        }

        let result = self
            .cdp
            .send("Runtime.callFunctionOn", params, session.as_deref())
            .await
            .map_err(|e| {
                let mapped = map_eval_error(e, session.as_deref());
                if matches!(mapped, DriverError::Stale) && world == World::Isolated {
                    self.shared.invalidate_isolated(&frame);
                }
                mapped
            });
        if let Some(doc_obj) = temp_doc_obj {
            self.shared.release_object_in_background(doc_obj, session);
        }
        let result = result?;
        Ok(parse_eval_result(&result, attachment, &frame, world, doc, return_by_value))
    }

    pub(crate) async fn release_refs(&self, refs: Vec<RemoteRef>) {
        if refs.is_empty() {
            return;
        }
        let mut set = tokio::task::JoinSet::new();
        for handle in refs {
            let cdp = self.shared.cdp.clone();
            // An earlier attachment's objects went with it.
            let Ok(id) = self.shared.object_id(&handle).map(str::to_string) else { continue };
            let session = self.shared.session_for(&handle.frame);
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
        let attachment = self.shared.attachment();
        let object_id = self.shared.object_id(node)?;
        let session = self.shared.session_for(&node.frame);
        let described = self
            .cdp
            .send("DOM.describeNode", json!({ "objectId": object_id }), session.as_deref())
            .await
            .map_err(map_cdp_error)?;
        let backend = described["node"]["backendNodeId"]
            .as_i64()
            .ok_or_else(|| DriverError::Protocol("Chrome did not describe the node".into()))?;
        let mut params = json!({ "backendNodeId": backend });
        let doc = match world {
            World::Main => self.shared.document_for(&node.frame),
            World::Isolated => {
                let (ctx, doc, _) = self.shared.isolated_context(self.cdp.as_ref(), &node.frame).await?;
                params["executionContextId"] = json!(ctx);
                doc
            }
        };
        let resolved = self
            .cdp
            .send("DOM.resolveNode", params, session.as_deref())
            .await
            .map_err(map_cdp_error)?;
        let object_id = str_of(&resolved["object"], "objectId");
        if object_id.is_empty() {
            return Err(DriverError::Protocol("Chrome could not resolve the node in the target world".into()));
        }
        Ok(Shared::remote_ref(attachment, node.frame.clone(), world, doc, &object_id))
    }

    pub(crate) async fn frame_element_ref(&self, frame: &FrameId) -> DriverResult<RemoteRef> {
        let attachment = self.shared.attachment();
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
        let (ctx, doc, _) = self.shared.isolated_context(self.cdp.as_ref(), &parent).await?;
        let resolved = self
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
        Ok(Shared::remote_ref(attachment, parent, World::Isolated, doc, &object_id))
    }

    pub(crate) async fn content_frame_id(&self, node: &RemoteRef) -> DriverResult<Option<FrameId>> {
        let object_id = self.shared.object_id(node)?;
        let session = self.shared.session_for(&node.frame);
        let described = self
            .cdp
            .send("DOM.describeNode", json!({ "objectId": object_id }), session.as_deref())
            .await
            .map_err(map_cdp_error)?;
        let frame_id = str_of(&described["node"], "frameId");
        Ok((!frame_id.is_empty()).then(|| FrameId::from(frame_id)))
    }

    pub(crate) async fn interrupt_execution(&self, frame: Option<&FrameId>) -> DriverResult<()> {
        let session = frame.and_then(|id| self.shared.session_for(id));
        let root = self.shared.cdp.send("Runtime.terminateExecution", json!({}), None);
        let child = async {
            match session.as_deref() {
                Some(s) => self.shared.cdp.send("Runtime.terminateExecution", json!({}), Some(s)).await,
                None => Ok(Value::Null),
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(1_000), async {
            let _ = tokio::join!(root, child);
        })
        .await;
        Ok(())
    }
}

/// Converts an execution budget into a positive CDP `Runtime.evaluate` `timeout` in milliseconds.
fn timeout_ms(timeout: Duration) -> u64 {
    timeout.as_millis().clamp(1, i32::MAX as u128) as u64
}

/// Formats `function(args...)` as a single `Runtime.evaluate` expression without shifting `function`'s line numbers.
/// Returns `None` when any argument is a remote object handle, which requires `Runtime.callFunctionOn`.
fn format_call_expression(function: &str, args: &[Arg]) -> Option<String> {
    let mut encoded = Vec::with_capacity(args.len());
    for arg in args {
        match arg {
            Arg::Json(v) => {
                let mut expr = String::new();
                push_json_expr(v, &mut expr)?;
                encoded.push(expr);
            }
            Arg::Undefined => encoded.push("undefined".to_string()),
            Arg::Ref(_) => return None,
        }
    }
    Some(format!("({function}\n)({})", encoded.join(", ")))
}

/// Encodes a JSON value as a JavaScript expression preserving JSON semantics (including own `__proto__` properties)
/// without calling a possibly patched `JSON.parse` in the page's main world.
fn push_json_expr(value: &Value, out: &mut String) -> Option<()> {
    match value {
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if k == "__proto__" {
                    // Computed property syntax creates an own data property instead of setting `[[Prototype]]`.
                    out.push_str("[\"__proto__\"]:");
                } else {
                    out.push_str(&serde_json::to_string(k).ok()?);
                    out.push(':');
                }
                push_json_expr(v, out)?;
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_expr(item, out)?;
            }
            out.push(']');
        }
        _ => out.push_str(&serde_json::to_string(value).ok()?),
    }
    Some(())
}

/// Extracts the V8 execution context id from a CDP `RemoteObjectId` (`<isolateId>.<contextId>.<id>`).
fn context_id_from_object_id(object_id: &str) -> Option<i64> {
    let mut parts = object_id.split('.');
    let _isolate = parts.next()?.parse::<i64>().ok()?;
    let context = parts.next()?.parse::<i64>().ok()?;
    let _id = parts.next()?.parse::<i64>().ok()?;
    (parts.next().is_none() && context > 0).then_some(context)
}

fn parse_eval_result(
    value: &Value,
    attachment: u64,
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
        let handle = Shared::remote_ref(attachment, frame.clone(), world, doc, object_id);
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
    let has_stack_trace = !details["stackTrace"].is_null();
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
    use browse_core::{CallOptions, FrameId, Realm, Returns, TabDriver, World};
    use serde_json::{Value, json};
    use tokio::sync::broadcast;

    use crate::{Cdp, CdpError, CdpEvent, CdpTabDriver};

    struct RecordCdp {
        events: broadcast::Sender<CdpEvent>,
        sent: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl Cdp for RecordCdp {
        async fn send(&self, method: &str, params: Value, _: Option<&str>) -> Result<Value, CdpError> {
            self.sent.lock().unwrap().push((method.to_string(), params));
            match method {
                "Page.getFrameTree" => Ok(json!({ "frameTree": { "frame": { "id": "main", "url": "https://example.com/", "loaderId": "l1" } } })),
                "Page.createIsolatedWorld" => Ok(json!({ "executionContextId": 7 })),
                "Runtime.evaluate" => Ok(json!({ "result": { "type": "object", "objectId": "iso-doc", "value": 42 } })),
                "DOM.describeNode" => Ok(json!({ "node": { "backendNodeId": 99 } })),
                "DOM.resolveNode" => Ok(json!({ "object": { "objectId": "main-doc" } })),
                "Runtime.callFunctionOn" => Ok(json!({ "result": { "type": "number", "value": 2 } })),
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn runtime_evaluate_sets_generate_preview_false_and_isolated_world_omits_universal_access() {
        let cdp = Arc::new(RecordCdp { events: broadcast::channel(16).0, sent: Mutex::new(Vec::new()) });
        let driver = CdpTabDriver::new(cdp.clone());
        let opts = CallOptions { returns: Returns::Json, await_promise: false, user_activation: false };

        let iso = Realm { frame: FrameId::from("main"), world: World::Isolated };
        driver.evaluate(&iso, "42", opts).await.unwrap().unwrap();
        let main = Realm { frame: FrameId::from("main"), world: World::Main };
        driver.evaluate(&main, "1 + 1", opts).await.unwrap().unwrap();

        let sent = cdp.sent.lock().unwrap();
        let worlds: Vec<_> = sent.iter().filter(|(m, _)| m == "Page.createIsolatedWorld").collect();
        assert_eq!(worlds.len(), 1);
        assert!(worlds[0].1.get("grantUniveralAccess").is_none(), "isolated world must not grant universal access");
        assert!(worlds[0].1.get("grantUniversalAccess").is_none());

        let evals: Vec<_> = sent.iter().filter(|(m, _)| m == "Runtime.evaluate").collect();
        assert_eq!(evals.len(), 2, "expected isolated eval + main-world document lookup");
        for (_, params) in evals {
            assert_eq!(params.get("generatePreview"), Some(&json!(false)), "Runtime.evaluate must set generatePreview: false: {params}");
        }
    }

    struct DetachCdp {
        events: broadcast::Sender<CdpEvent>,
    }

    #[async_trait]
    impl Cdp for DetachCdp {
        async fn send(&self, method: &str, params: Value, _session: Option<&str>) -> Result<Value, CdpError> {
            match method {
                "Page.getFrameTree" => Ok(json!({ "frameTree": { "frame": { "id": "main", "url": "https://example.com/", "loaderId": "l1" } } })),
                "Page.createIsolatedWorld" => Ok(json!({ "executionContextId": 7 })),
                "DOM.describeNode" => Ok(json!({ "node": { "backendNodeId": 99 } })),
                "DOM.resolveNode" => Ok(json!({ "object": { "objectId": "main-doc" } })),
                "Runtime.evaluate" if params["expression"] == "document" => {
                    Ok(json!({ "result": { "type": "object", "objectId": "iso-doc" } }))
                }
                "Runtime.evaluate" | "Runtime.callFunctionOn" => {
                    Err(CdpError::Detached("Target closed".into()))
                }
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn child_session_detach_maps_to_stale_while_root_detach_stays_closed() {
        use browse_core::{CloseReason, DriverError, Receiver};

        let events = broadcast::channel(16).0;
        let cdp = Arc::new(DetachCdp { events: events.clone() });
        let driver = CdpTabDriver::new(cdp);
        // Seed the main frame and attach a child OOPIF frame on a child session.
        let _ = driver.frames().await.unwrap();
        events
            .send(CdpEvent {
                method: "Page.frameAttached".into(),
                params: json!({ "frameId": "child", "parentFrameId": "main" }),
                session_id: Some("oopif-1".into()),
            })
            .unwrap();
        for _ in 0..50 {
            if driver.frames().await.unwrap().iter().any(|f| f.id.as_str() == "child") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(driver.frames().await.unwrap().iter().any(|f| f.id.as_str() == "child"));

        let opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };
        let child_iso = Realm { frame: FrameId::from("child"), world: World::Isolated };
        let child_main = Realm { frame: FrameId::from("child"), world: World::Main };
        let root_iso = Realm { frame: FrameId::from("main"), world: World::Isolated };
        let root_main = Realm { frame: FrameId::from("main"), world: World::Main };

        assert!(matches!(driver.evaluate(&child_iso, "1", opts).await, Err(DriverError::Stale)));
        assert!(matches!(driver.evaluate(&child_main, "1", opts).await, Err(DriverError::Stale)));
        assert!(matches!(driver.call(&Receiver::Global(child_iso), "() => 1", &[], opts).await, Err(DriverError::Stale)));
        assert!(matches!(driver.call(&Receiver::Global(child_main), "() => 1", &[], opts).await, Err(DriverError::Stale)));

        assert!(matches!(driver.evaluate(&root_iso, "1", opts).await, Err(DriverError::Closed(CloseReason::Detached(_)))));
        assert!(matches!(driver.evaluate(&root_main, "1", opts).await, Err(DriverError::Closed(CloseReason::Detached(_)))));
        assert!(matches!(driver.call(&Receiver::Global(root_iso), "() => 1", &[], opts).await, Err(DriverError::Closed(CloseReason::Detached(_)))));
        assert!(matches!(driver.call(&Receiver::Global(root_main), "() => 1", &[], opts).await, Err(DriverError::Closed(CloseReason::Detached(_)))));
        // Typed mid-flight interruption stays Interrupted on both root and child sessions, and typed Protocol
        // errors containing detach text are never promoted to Closed(Detached) or Stale.
        for session in [None, Some("oopif-1")] {
            assert!(matches!(
                super::map_eval_error(CdpError::Interrupted { message: "cut off".into(), reattached: false }, session),
                DriverError::Interrupted { reattached: false, .. }
            ));
            for raw in ["Detached while handling command.", "prefix: Detached while handling command."] {
                assert!(matches!(super::map_eval_error(CdpError::Protocol(raw.into()), session), DriverError::Protocol(_)));
            }
        }
        assert!(matches!(
            super::map_eval_error(CdpError::Protocol(r#"{"code":-32000,"message":"Execution context was destroyed."}"#.into()), None),
            DriverError::Stale
        ));
        assert!(matches!(
            super::map_eval_error(CdpError::Protocol("prefix: Execution context was destroyed.".into()), None),
            DriverError::Protocol(_)
        ));
    }

    struct SlowReleaseCdp {
        events: broadcast::Sender<CdpEvent>,
        released: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Cdp for SlowReleaseCdp {
        async fn send(&self, method: &str, params: Value, _session: Option<&str>) -> Result<Value, CdpError> {
            match method {
                "Page.getFrameTree" => Ok(json!({ "frameTree": { "frame": { "id": "main", "url": "https://example.com/", "loaderId": "l1" } } })),
                "Page.createIsolatedWorld" => Ok(json!({ "executionContextId": 7 })),
                "DOM.describeNode" => Ok(json!({ "node": { "backendNodeId": 99 } })),
                "DOM.resolveNode" => Ok(json!({ "object": { "objectId": "main-doc" } })),
                "Runtime.evaluate" if params["expression"] == "document" => {
                    Ok(json!({ "result": { "type": "object", "objectId": "iso-doc" } }))
                }
                "Runtime.callFunctionOn" => Ok(json!({ "result": { "type": "string", "value": "sync-ok" } })),
                "Runtime.releaseObject" => {
                    if let Some(id) = params["objectId"].as_str() {
                        self.released.lock().unwrap().push(id.to_string());
                    }
                    std::future::pending().await
                }
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn main_world_eval_returns_result_without_waiting_on_release_object() {
        use std::time::Duration;
        use browse_core::{Evaluated, Receiver};

        let events = broadcast::channel(16).0;
        let cdp = Arc::new(SlowReleaseCdp { events, released: Mutex::new(Vec::new()) });
        let driver = CdpTabDriver::new(cdp.clone());
        let opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };
        let realm = Realm { frame: FrameId::from("main"), world: World::Main };

        let started = std::time::Instant::now();
        let eval_res = driver.evaluate(&realm, "'sync-ok'", opts).await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(100), "evaluate waited on releaseObject: {:?}", started.elapsed());
        assert!(matches!(eval_res, Evaluated::Json(v) if v == json!("sync-ok")));

        let started = std::time::Instant::now();
        let call_res = driver.call(&Receiver::Global(realm), "() => 'sync-ok'", &[], opts).await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(100), "call waited on releaseObject: {:?}", started.elapsed());
        assert!(matches!(call_res, Evaluated::Json(v) if v == json!("sync-ok")));

        for _ in 0..20 {
            if cdp.released.lock().unwrap().iter().filter(|id| id.as_str() == "main-doc").count() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            cdp.released.lock().unwrap().iter().filter(|id| id.as_str() == "main-doc").count() >= 2,
            "expected Runtime.releaseObject to still be dispatched in the background"
        );
    }

    struct TimeoutCdp {
        events: broadcast::Sender<CdpEvent>,
        sent: Mutex<Vec<(String, Value, Option<String>)>>,
        terminate_next: Mutex<Option<String>>,
        resolve_object_id: Mutex<String>,
        resolve_delay: Mutex<Option<std::time::Duration>>,
    }

    #[async_trait]
    impl Cdp for TimeoutCdp {
        async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, CdpError> {
            self.sent.lock().unwrap().push((method.to_string(), params.clone(), session.map(str::to_string)));
            match method {
                "Page.getFrameTree" => Ok(json!({ "frameTree": { "frame": { "id": "main", "url": "https://example.com/", "loaderId": "l1" } } })),
                "Page.createIsolatedWorld" => Ok(json!({ "executionContextId": 7 })),
                "Runtime.terminateExecution" => Err(CdpError::Protocol(
                    r#"{"code":-32000,"message":"Runtime.terminateExecution is not allowed for untrusted clients"}"#.into(),
                )),
                "Runtime.evaluate" if params["expression"] == "document" => {
                    Ok(json!({ "result": { "type": "object", "objectId": "iso-doc" } }))
                }
                "DOM.describeNode" => Ok(json!({ "node": { "backendNodeId": 99 } })),
                "DOM.resolveNode" => {
                    let delay = self.resolve_delay.lock().unwrap().take();
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    }
                    let object_id = self.resolve_object_id.lock().unwrap().clone();
                    Ok(json!({ "object": { "objectId": object_id } }))
                }
                "Runtime.evaluate" => {
                    if let Some(msg) = self.terminate_next.lock().unwrap().take() {
                        return Err(CdpError::Protocol(msg));
                    }
                    Ok(json!({ "result": { "type": "number", "value": 42 } }))
                }
                "Runtime.callFunctionOn" => Ok(json!({ "result": { "type": "number", "value": 99 } })),
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn call_with_timeout_uses_runtime_evaluate_and_maps_termination() {
        use std::time::Duration;
        use browse_core::{Arg, DocumentId, DriverError, Evaluated, GuardedTabDriver, Receiver, RemoteRef, TabPolicy};

        struct AllowAll;
        impl TabPolicy for AllowAll {}

        let events = broadcast::channel(16).0;
        let cdp = Arc::new(TimeoutCdp {
            events: events.clone(),
            sent: Mutex::new(Vec::new()),
            terminate_next: Mutex::new(None),
            resolve_object_id: Mutex::new("-12345.9.1".into()),
            resolve_delay: Mutex::new(None),
        });
        let raw = CdpTabDriver::new(cdp.clone());
        let driver: Arc<dyn TabDriver> = GuardedTabDriver::new(raw.clone(), Arc::new(AllowAll));
        let opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };

        // Isolated world uses Runtime.evaluate with contextId and timeout, and GuardedTabDriver forwards it.
        let iso = Realm { frame: FrameId::from("main"), world: World::Isolated };
        let args = [Arg::Undefined, Arg::Json(Value::String(r#"{"k":1}"#.into()))];
        let res = driver.call_with_timeout(&Receiver::Global(iso.clone()), "function (a, b) { return 42; }", &args, opts, Some(Duration::from_millis(1500))).await.unwrap().unwrap();
        assert!(matches!(res, Evaluated::Json(v) if v == json!(42)));

        // Root frame main world pins contextId from its resolved document (no Runtime.enable).
        let main = Realm { frame: FrameId::from("main"), world: World::Main };
        driver.call_with_timeout(&Receiver::Global(main), "() => 42", &[], opts, Some(Duration::from_millis(500))).await.unwrap().unwrap();
        assert_eq!(super::timeout_ms(Duration::from_micros(100)), 1);

        // Same-process child iframe main world extracts contextId from the resolved document's RemoteObjectId.
        events.send(CdpEvent {
            method: "Page.frameAttached".into(),
            params: json!({ "frameId": "sub", "parentFrameId": "main" }),
            session_id: None,
        }).unwrap();
        for _ in 0..50 {
            if raw.frames().await.unwrap().iter().any(|f| f.id.as_str() == "sub") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let sub_main = Realm { frame: FrameId::from("sub"), world: World::Main };
        driver.call_with_timeout(&Receiver::Global(sub_main), "() => 42", &[], opts, Some(Duration::from_millis(800))).await.unwrap().unwrap();

        // Calls carrying a remote object handle fall back to Runtime.callFunctionOn (which has no timeout param).
        let handle = RemoteRef::new(FrameId::from("main"), World::Isolated, DocumentId(1), "el-1".to_string());
        let res = driver.call_with_timeout(&Receiver::Ref(handle.clone()), "function (el) { return 99; }", &[Arg::Ref(handle)], opts, Some(Duration::from_millis(500))).await.unwrap().unwrap();
        assert!(matches!(res, Evaluated::Json(v) if v == json!(99)));

        // Both raw and chrome.debugger-wrapped termination errors become DriverError::Terminated.
        for msg in [
            "Execution was terminated",
            r#"{"code":-32000,"message":"Execution was terminated"}"#,
        ] {
            *cdp.terminate_next.lock().unwrap() = Some(msg.into());
            let err = driver.call_with_timeout(&Receiver::Global(iso.clone()), "() => { while (true) {} }", &[], opts, Some(Duration::from_millis(200))).await.unwrap_err();
            assert!(matches!(err, DriverError::Terminated), "{msg}: {err:?}");
            assert!(err.is_uncertain_delivery());
        }
        assert!(matches!(
            super::map_eval_error(CdpError::Protocol("prefix: Execution was terminated".into()), None),
            DriverError::Protocol(_)
        ));

        // With awaitPromise: true, V8 reports a timeout-terminated Runtime.evaluate as -32603 "Internal error".
        let budget = Duration::from_millis(500);
        for msg in ["Internal error", r#"{"code":-32603,"message":"Internal error"}"#] {
            assert!(
                matches!(super::map_timed_eval_error(CdpError::Protocol(msg.into()), None, true, budget, budget), DriverError::Terminated),
                "{msg}"
            );
            // Early Internal error or awaitPromise: false stays a protocol error.
            assert!(matches!(
                super::map_timed_eval_error(CdpError::Protocol(msg.into()), None, true, Duration::from_millis(5), budget),
                DriverError::Protocol(_)
            ));
            assert!(matches!(
                super::map_timed_eval_error(CdpError::Protocol(msg.into()), None, false, budget, budget),
                DriverError::Protocol(_)
            ));
        }

        let sent = cdp.sent.lock().unwrap();
        assert!(!sent.iter().any(|(m, _, _)| m == "Runtime.enable"), "must never enable Runtime");
        let timed: Vec<&Value> = sent
            .iter()
            .filter(|(m, p, _)| m == "Runtime.evaluate" && p.get("timeout").is_some())
            .map(|(_, p, _)| p)
            .collect();
        assert_eq!(timed.len(), 5);
        assert_eq!(timed[0]["contextId"], json!(7));
        assert!((1..=1500).contains(&timed[0]["timeout"].as_u64().unwrap()));
        assert_eq!(timed[0]["generatePreview"], json!(false));
        assert_eq!(timed[0]["expression"], json!("(function (a, b) { return 42; }\n)(undefined, \"{\\\"k\\\":1}\")"));
        assert_eq!(timed[1]["contextId"], json!(9));
        assert!((1..=500).contains(&timed[1]["timeout"].as_u64().unwrap()));
        assert_eq!(timed[2]["contextId"], json!(9));
        assert!((1..=800).contains(&timed[2]["timeout"].as_u64().unwrap()));
        let calls: Vec<&Value> = sent.iter().filter(|(m, _, _)| m == "Runtime.callFunctionOn").map(|(_, p, _)| p).collect();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].get("timeout").is_none());
    }

    #[tokio::test]
    async fn call_with_timeout_rechecks_deadline_and_rejects_unparseable_object_id() {
        use std::time::Duration;
        use browse_core::{DriverError, Receiver};

        let cdp = Arc::new(TimeoutCdp {
            events: broadcast::channel(16).0,
            sent: Mutex::new(Vec::new()),
            terminate_next: Mutex::new(None),
            resolve_object_id: Mutex::new("-12345.9.1".into()),
            resolve_delay: Mutex::new(None),
        });
        let driver = CdpTabDriver::new(cdp.clone());
        let opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };
        let main = Receiver::Global(Realm { frame: FrameId::from("main"), world: World::Main });

        // Slow document resolution that consumes part of the budget shrinks the Runtime.evaluate timeout.
        *cdp.resolve_delay.lock().unwrap() = Some(Duration::from_millis(80));
        driver.call_with_timeout(&main, "() => 42", &[], opts, Some(Duration::from_millis(500))).await.unwrap().unwrap();
        let shrunk = cdp
            .sent
            .lock()
            .unwrap()
            .iter()
            .find_map(|(m, p, _)| (m == "Runtime.evaluate").then(|| p.get("timeout")?.as_u64()).flatten())
            .expect("expected timed Runtime.evaluate");
        assert!((1..=450).contains(&shrunk), "expected remaining budget, got {shrunk} ms");

        // Document resolution finishing after the budget expires must not dispatch user code.
        cdp.sent.lock().unwrap().clear();
        *cdp.resolve_delay.lock().unwrap() = Some(Duration::from_millis(60));
        let err = driver.call_with_timeout(&main, "() => 42", &[], opts, Some(Duration::from_millis(20))).await.unwrap_err();
        assert!(matches!(err, DriverError::Timeout(d) if d == Duration::from_millis(20)), "{err:?}");
        assert!(
            !cdp.sent.lock().unwrap().iter().any(|(m, p, _)| m == "Runtime.evaluate" && p["expression"] != "document"),
            "must not dispatch user code after deadline expiry"
        );

        // Unparseable main-world document object IDs fail closed instead of falling back to unbounded callFunctionOn.
        cdp.sent.lock().unwrap().clear();
        *cdp.resolve_object_id.lock().unwrap() = "opaque-main-doc".into();
        let err = driver.call_with_timeout(&main, "() => 42", &[], opts, Some(Duration::from_millis(500))).await.unwrap_err();
        assert!(matches!(err, DriverError::Protocol(_)), "{err:?}");
        let sent = cdp.sent.lock().unwrap();
        assert!(!sent.iter().any(|(m, _, _)| m == "Runtime.callFunctionOn"), "must not fall back to callFunctionOn");
        assert!(!sent.iter().any(|(m, p, _)| m == "Runtime.evaluate" && p["expression"] != "document"));
    }

    #[test]
    fn format_call_expression_preserves_own_proto_property() {
        use browse_core::Arg;

        let value: Value = serde_json::from_str(
            r#"{"__proto__":{"polluted":true},"nested":[{"__proto__":null,"ok":1}]}"#,
        )
        .unwrap();
        let expr = super::format_call_expression("function (x) { return x; }", &[Arg::Json(value)]).unwrap();
        assert_eq!(
            expr,
            "(function (x) { return x; }\n)({[\"__proto__\"]:{\"polluted\":true},\"nested\":[{[\"__proto__\"]:null,\"ok\":1}]})"
        );
    }
}
