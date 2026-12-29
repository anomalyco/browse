//! WebMCP (`navigator.modelContext`) tool discovery and invocation across frames.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use browse_core::{Arg as DriverArg, CallOptions, Evaluated, FrameId, Realm, Receiver, Returns, ToolContext, ToolOutput, World};
use serde_json::{Map, Value, json};

use crate::page::{TabPage, truncate, v};
use crate::tools::{json_output, open, str_arg, timeout_arg};

const MAX_WEBMCP_TOOLS: usize = 100;

pub(crate) async fn webmcp(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open(&ctx, &args).await?;
    let action = str_arg(&args, "action").unwrap_or("list");
    let timeout = timeout_arg(&args, 5_000);
    c.page.ensure_no_dialog().await?;
    let frames = c.page.frames();
    let mut counts = std::collections::HashMap::new();
    for frame in &frames {
        *counts.entry(frame.url.clone()).or_insert(0) += 1;
    }
    let mut available = false;
    let mut discovered: usize = 0;
    let mut tools: Vec<(String, bool, Value)> = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        let label = if counts[&frame.url] > 1 { format!("{} (frame {index})", frame.url) } else { frame.url.clone() };
        let listed = tokio::time::timeout(timeout, c.page.call_value(&frame.id, "webmcpList", vec![], false)).await;
        // A polyfill defines modelContext in the page's own world only; look there when browse's world has none.
        let (listed, main_world) = match listed {
            Ok(Ok(Value::Null)) => (tokio::time::timeout(timeout, webmcp_main_world(&c.page, &frame.id, "webmcpList", vec![])).await, true),
            other => (other, false),
        };
        let Ok(Ok(Value::Array(list))) = listed else { continue };
        available = true;
        for raw in list {
            discovered += 1;
            if tools.len() >= MAX_WEBMCP_TOOLS {
                continue;
            }
            let name = raw["name"].as_str().unwrap_or("").trim().to_string();
            if name.is_empty() {
                continue;
            }
            let mut tool = Map::new();
            tool.insert("name".into(), json!(name));
            if let Some(title) = raw["title"].as_str() {
                tool.insert("title".into(), json!(truncate(title, 200)));
            }
            tool.insert("description".into(), json!(raw["description"].as_str().unwrap_or("").chars().take(1_000).collect::<String>()));
            if let Some(schema) = raw.get("inputSchema").filter(|s| s.to_string().len() <= 32_000) {
                tool.insert("inputSchema".into(), schema.clone());
            }
            if let Some(annotations) = raw.get("annotations").filter(|a| a.as_object().map(|o| o.values().any(|v| v.as_bool() == Some(true))).unwrap_or(false)) {
                tool.insert("annotations".into(), annotations.clone());
            }
            if let Some(origin) = raw["origin"].as_str() {
                tool.insert("origin".into(), json!(origin));
            }
            tool.insert("frame".into(), json!(label));
            tool.insert("frameUrl".into(), json!(frame.url));
            if main_world {
                tool.insert("world".into(), json!("main"));
            }
            tools.push((frame.id.clone(), main_world, Value::Object(tool)));
        }
    }
    let result = match action {
        "list" => Ok(json_output(json!({ "available": available, "tools": tools.iter().map(|(_, _, t)| t).collect::<Vec<_>>(), "omitted": discovered.saturating_sub(MAX_WEBMCP_TOOLS) }))),
        "call" => {
            let name = str_arg(&args, "name").filter(|n| !n.trim().is_empty()).ok_or_else(|| anyhow!("webmcp call needs a tool name"))?;
            let frame_filter = str_arg(&args, "frame");
            let matches: Vec<&(String, bool, Value)> = tools
                .iter()
                .filter(|(_, _, t)| t["name"] == name && frame_filter.map(|f| t["frame"] == f || t["frameUrl"] == f).unwrap_or(true))
                .collect();
            if matches.is_empty() {
                let names: std::collections::BTreeSet<&str> = tools.iter().filter_map(|(_, _, t)| t["name"].as_str()).collect();
                let available = if names.is_empty() { " The page does not register any WebMCP tools.".to_string() } else { format!(" Available tools: {}.", names.into_iter().collect::<Vec<_>>().join(", ")) };
                bail!("No WebMCP tool named {name:?}{}.{available}", frame_filter.map(|f| format!(" in frame {f}")).unwrap_or_default());
            }
            if matches.len() > 1 {
                bail!("WebMCP tool {name:?} is registered in multiple frames; pass frame. Matching frames: {}", matches.iter().map(|(_, _, t)| t["frame"].as_str().unwrap_or("")).collect::<Vec<_>>().join(", "));
            }
            let (frame, main_world, _) = matches[0];
            let input = args.get("input").cloned().unwrap_or(json!({}));
            let input_json = serde_json::to_string(&input)?;
            let called = if *main_world {
                tokio::time::timeout(timeout, webmcp_main_world(&c.page, frame, "webmcpCall", vec![json!(name), json!(input_json)])).await
            } else {
                tokio::time::timeout(timeout, c.page.call_value(frame, "webmcpCall", vec![v(name), v(input_json)], false)).await
            };
            match called {
                Ok(Ok(value)) => Ok(ToolOutput::text(serde_json::to_string(&value).unwrap_or_else(|_| "null".into()))),
                Ok(Err(error)) => Err(error),
                Err(_) => Err(anyhow!("WebMCP tool {name:?} timed out after {} ms", timeout.as_millis())),
            }
        }
        other => Err(anyhow!("action must be list or call; got {other:?}")),
    };
    c.page.release().await;
    result
}

/// Runs one of the WebMCP helpers in the page's main world of `frame` (visible to the page; only used when the
/// isolated world has no modelContext).
async fn webmcp_main_world(page: &Arc<TabPage>, frame: &str, method: &str, args: Vec<Value>) -> Result<Value> {
    let source = page.call_value(frame, "methodSource", vec![v(method)], false).await?;
    let source = source.as_str().ok_or_else(|| anyhow!("browse could not read its WebMCP helper"))?;
    let (declaration, arguments) = encode_main_world_call(source, method, args);
    let realm = Realm { frame: FrameId::from(frame), world: World::Main };
    let outcome = page
        .call_driver(
            &Receiver::Global(realm),
            &declaration,
            &arguments,
            CallOptions { returns: Returns::Json, await_promise: true, user_activation: false },
        )
        .await?;
    match outcome {
        Err(details) => bail!("{}", details.message),
        Ok(Evaluated::Json(value)) => Ok(value),
        Ok(_) => Ok(Value::Null),
    }
}

/// Builds the main-world wrapper and direct JSON arguments for a WebMCP helper method without calling
/// `JSON.parse` or spreading through `Array.prototype[Symbol.iterator]` in the page's world.
fn encode_main_world_call(source: &str, method: &str, args: Vec<Value>) -> (String, Vec<DriverArg>) {
    let params = (0..args.len()).map(|i| format!("a{i}")).collect::<Vec<_>>().join(", ");
    let declaration = format!("function ({params}) {{ return ({{ {source} }}).{method}({params}) }}");
    let arguments = args.into_iter().map(DriverArg::Json).collect();
    (declaration, arguments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_world_call_passes_json_args_without_json_parse() {
        let (list_decl, list_args) = encode_main_world_call("webmcpList() { return null }", "webmcpList", vec![]);
        assert_eq!(list_decl, "function () { return ({ webmcpList() { return null } }).webmcpList() }");
        assert!(!list_decl.contains("JSON.parse"));
        assert!(!list_decl.contains("..."));
        assert!(list_args.is_empty());

        let (call_decl, call_args) = encode_main_world_call(
            "webmcpCall(name, inputJson) { return name }",
            "webmcpCall",
            vec![json!("search"), json!(r#"{"q":"hi"}"#)],
        );
        assert_eq!(
            call_decl,
            "function (a0, a1) { return ({ webmcpCall(name, inputJson) { return name } }).webmcpCall(a0, a1) }"
        );
        assert!(!call_decl.contains("JSON.parse"));
        assert!(!call_decl.contains("..."));
        assert_eq!(call_args.len(), 2);
        assert!(matches!(&call_args[0], DriverArg::Json(Value::String(s)) if s == "search"));
        assert!(matches!(&call_args[1], DriverArg::Json(Value::String(s)) if s == r#"{"q":"hi"}"#));
    }
}
