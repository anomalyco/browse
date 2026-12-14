//! `browse mcp`: a stdio MCP server (newline-delimited JSON-RPC 2.0) that forwards to the relay and nothing more. It
//! speaks both protocol eras: a pre-2026 client opens with `initialize` (the newest revision it offers), and a
//! 2026-07-28 client skips the handshake, probes with `server/discover` and then sends the per-request `_meta` envelope
//! on every call. It passes the client's `clientInfo.name` along (browse_core::CLIENT_HEADER), and the tools it was
//! started with `--tools plain|execute|all` for (browse_core::TOOLS_HEADER), and the relay decides the tools and
//! instructions that client gets.
//!
//! A pooled server can serve several agent sessions of a client at once. Tabs are addressed by the ids the relay hands
//! out, so a call works with any tab id or group label it was given.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use browse_core::{Content, ToolCallRequest, ToolOutput};
use serde_json::{Value, json};

use crate::{VERSION, relay, update};

/// The revision that needs no `initialize`: requests carry their own `_meta` envelope, and every result says
/// `resultType`. A client probes it with `server/discover`; failing that it falls back to `initialize`.
const MODERN: &str = "2026-07-28";
/// What an `initialize` may negotiate (the newest first). A 2026-07-28 client never initializes.
const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// The per-request `_meta` keys of protocol revision 2026-07-28.
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
/// The Skills extension (SEP-2640): a client that declares it gets browse's instructions as one skill instead of as
/// `instructions`; every other client gets `instructions` and no skill.
const SKILLS: &str = "io.modelcontextprotocol/skills";
const SKILL_URI: &str = "skill://browse/SKILL.md";
const SKILL_DESCRIPTION: &str = "How to drive the user's real browser with browse's tools: tabs, snapshot refs, verifying each step, when to hand a login to the user and closing tabs. Read it before using browse's tools.";

#[derive(Default)]
struct Running {
    count: Mutex<usize>,
    idle: Condvar,
    /// Tool calls in flight, by their JSON-RPC id (as JSON text).
    calls: Mutex<HashMap<String, Pending>>,
}

struct Pending {
    /// The key the relay knows the call by (browse_core::CALL_HEADER).
    key: String,
    /// The client sent `notifications/cancelled` for it, so it gets no answer.
    cancelled: bool,
}

/// The surface `browse mcp --tools <plain|execute|all>` (or `--tools=<...>`) asks for, lowercased. Other arguments are
/// left alone, as they always were.
fn requested_tools(args: &[String]) -> anyhow::Result<Option<String>> {
    let mut requested = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = match arg.strip_prefix("--tools") {
            Some("") => args.next().map(String::as_str),
            Some(rest) => match rest.strip_prefix('=') {
                Some(value) => Some(value),
                None => continue,
            },
            None => continue,
        };
        match value.and_then(browse_relay::surface::Surface::parse) {
            Some(_) => requested = value.map(|v| v.trim().to_ascii_lowercase()),
            None => anyhow::bail!("--tools takes plain, execute or all"),
        }
    }
    Ok(requested)
}

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let requested = requested_tools(args)?;
    let tools = requested.as_deref();
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let running = Arc::new(Running::default());
    let noted = Arc::new(AtomicBool::new(false));
    let mut client = String::new();
    let mut modern = false;
    let mut skills = false;
    // The skill file this connection was given, so the entry and every read of it agree for as long as the client
    // keeps the entry (it lists skills once). The relay can change in between: an update, or a slow answer that
    // falls back to this build's instructions.
    let mut skill: Option<(String, String)> = None;
    let mut line = String::new();
    let mut stdin = std::io::stdin().lock();
    loop {
        line.clear();
        if stdin.read_line(&mut line)? == 0 {
            break;
        }
        let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
            if !line.trim().is_empty() {
                write(&out, &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}));
            }
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            // Notifications need no answer; a cancelled call is stopped in the relay.
            if message.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
                && let Some(request) = message.pointer("/params/requestId")
            {
                cancel(&running, request);
            }
            continue;
        };
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        // A 2026-07-28 request carries its identity with it: the client's name and the revision it speaks. Learning
        // them from any request keeps a pooled connection's tools right after `server/discover`.
        if let Some(meta) = params.get("_meta") {
            if let Some(name) = meta.get(META_CLIENT).and_then(|info| info.get("name")).and_then(Value::as_str) {
                client = name.to_string();
            }
            if meta.get(META_VERSION).and_then(Value::as_str) == Some(MODERN) || method == "server/discover" {
                modern = true;
            }
            if let Some(capabilities) = meta.get(META_CAPABILITIES) {
                skills = declares_skills(capabilities);
            }
        }
        match method {
            "initialize" => {
                // The handshake is the older era's: whatever probe came before, this connection's results keep the
                // initialize shape from here on.
                modern = false;
                skill = None;
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
                let version = PROTOCOLS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOLS[0]);
                client = params.pointer("/clientInfo/name").and_then(Value::as_str).unwrap_or_default().to_string();
                skills = params.get("capabilities").is_some_and(declares_skills);
                let mut result = json!({
                    "protocolVersion": version,
                    "capabilities": capabilities(json!({"listChanged": false}), skills),
                    "serverInfo": {"name": "browse", "version": VERSION},
                });
                if !skills {
                    result["instructions"] = json!(relay::instructions(&client, tools));
                }
                reply(&out, id, result);
            }
            // The 2026-07-28 probe: this is what tells a client the server speaks the modern era, and what it lists
            // as the tools, instructions and capabilities a pooled connection gets.
            "server/discover" => {
                modern = true;
                let mut result = json!({
                    "resultType": "complete",
                    "supportedVersions": [MODERN, PROTOCOLS[0], PROTOCOLS[1], PROTOCOLS[2], PROTOCOLS[3]],
                    "capabilities": capabilities(json!({}), skills),
                    "ttlMs": 0,
                    "cacheScope": "private",
                    "_meta": { META_SERVER: {"name": "browse", "version": VERSION} },
                });
                if !skills {
                    result["instructions"] = json!(relay::instructions(&client, tools));
                }
                reply(&out, id, result);
            }
            "ping" => reply(&out, id, if modern { json!({ "resultType": "complete" }) } else { json!({}) }),
            "tools/list" => {
                let tools = relay::specs(Some(&client), tools);
                reply(&out, id, if modern { listed(json!({ "tools": tools })) } else { json!({ "tools": tools }) });
            }
            "tools/call" => {
                let (out, running, noted, client) = (out.clone(), running.clone(), noted.clone(), client.clone());
                *running.count.lock().unwrap() += 1;
                let key = format!("{:016x}{:016x}", crate::session::random_u64(), crate::session::random_u64());
                running.calls.lock().unwrap().insert(id.to_string(), Pending { key: key.clone(), cancelled: false });
                std::thread::spawn(move || {
                    let mut result = call(&params, &client, &key);
                    let cancelled = running.calls.lock().unwrap().remove(&id.to_string()).is_some_and(|p| p.cancelled);
                    // Once per process: a notify-only install tells the agent about an update to pass on.
                    if let Some((summary, command)) = update::pending_notice()
                        && params.get("name").and_then(Value::as_str) != Some("status")
                        && !noted.swap(true, Ordering::SeqCst)
                    {
                        result.content.push(Content::Text {
                            text: format!("Note: browse has an update: {summary}. Tell the user they can run `{command}`, or ask you to run it for them."),
                        });
                    }
                    // A cancelled request gets no response (MCP cancellation).
                    if !cancelled {
                        let mut value = serde_json::to_value(result).unwrap_or(Value::Null);
                        if modern && let Value::Object(object) = &mut value {
                            object.insert("resultType".into(), json!("complete"));
                        }
                        reply(&out, id, value);
                    }
                    let mut count = running.count.lock().unwrap();
                    *count -= 1;
                    running.idle.notify_all();
                });
            }
            "resources/list" => {
                let resources = if skills { json!([{ "uri": SKILL_URI, "name": "browse", "description": SKILL_DESCRIPTION, "mimeType": "text/markdown" }]) } else { json!([]) };
                reply(&out, id, if modern { listed(json!({ "resources": resources })) } else { json!({ "resources": resources }) });
            }
            "resources/read" => match params.get("uri").and_then(Value::as_str) {
                Some(SKILL_URI) if skills => {
                    let text = frozen(&mut skill, &client, || skill_file(&client, tools)).to_string();
                    let result = json!({ "contents": [{ "uri": SKILL_URI, "mimeType": "text/markdown", "text": text }] });
                    reply(&out, id, if modern { cached(result) } else { result });
                }
                uri => unknown(&out, id, uri),
            },
            "skills/list" if skills => {
                let entry = skill_entry(frozen(&mut skill, &client, || skill_file(&client, tools)));
                reply(&out, id, listed(json!({ "skills": [entry] })));
            }
            "skills/get" if skills => match params.get("uri").and_then(Value::as_str) {
                Some(SKILL_URI) => {
                    let entry = skill_entry(frozen(&mut skill, &client, || skill_file(&client, tools)));
                    reply(&out, id, cached(json!({ "skill": entry })));
                }
                uri => unknown(&out, id, uri),
            },
            "prompts/list" => reply(&out, id, if modern { listed(json!({ "prompts": [] })) } else { json!({ "prompts": [] }) }),
            _ => write(&out, &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {method}")}})),
        }
    }
    // stdin closed: nobody reads the answers anymore, so give quick calls a moment and exit. The relay stops the calls
    // of a client process that is gone.
    let count = running.count.lock().unwrap();
    let _ = running.idle.wait_timeout_while(count, Duration::from_secs(2), |n| *n > 0);
    Ok(())
}

/// Whether a client's capabilities declare the Skills extension.
fn declares_skills(capabilities: &Value) -> bool {
    capabilities.get("extensions").and_then(|extensions| extensions.get(SKILLS)).is_some_and(|skills| !skills.is_null())
}

/// browse's capabilities: tools, plus for a client that loads skills, the resources its skill is read through and the
/// extension.
fn capabilities(tools: Value, skills: bool) -> Value {
    if skills { json!({ "tools": tools, "resources": {}, "extensions": { SKILLS: {} } }) } else { json!({ "tools": tools }) }
}

/// The skill's SKILL.md: frontmatter, then the instructions this client would otherwise get.
fn skill_file(client: &str, tools: Option<&str>) -> String {
    format!(
        "---\nname: browse\ndescription: {}\n---\n\n{}\n",
        serde_json::to_string(SKILL_DESCRIPTION).expect("skill description is a valid JSON string"),
        relay::instructions(client, tools).trim_end()
    )
}

/// The skill file kept for `client`, built the first time it's asked for. A different client name on a pooled
/// connection gets its own.
fn frozen<'a>(kept: &'a mut Option<(String, String)>, client: &str, build: impl FnOnce() -> String) -> &'a str {
    if kept.as_ref().is_none_or(|(owner, _)| owner != client) {
        *kept = Some((client.to_string(), build()));
    }
    kept.as_ref().map(|(_, file)| file.as_str()).unwrap_or_default()
}

fn skill_entry(file: &str) -> Value {
    use sha2::{Digest, Sha256};
    let digest: String = Sha256::digest(file.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    json!({
        "uri": SKILL_URI,
        "frontmatter": { "name": "browse", "description": SKILL_DESCRIPTION },
        "resources": [{ "uri": SKILL_URI, "digest": format!("sha256:{digest}"), "size": file.len() }],
    })
}

/// The skill and resource methods' error for a URI browse doesn't serve.
fn unknown(out: &Mutex<std::io::Stdout>, id: Value, uri: Option<&str>) {
    let message = match uri {
        Some(uri) => format!("Unknown resource: {uri}; browse serves {SKILL_URI}"),
        None => "uri is required".to_string(),
    };
    write(out, &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": message}}));
}

/// A 2026-07-28 single-item result: `resultType` plus the cache hints.
fn cached(value: Value) -> Value {
    listed(value)
}

/// A 2026-07-28 list result: the era's `resultType` plus the cache hints its schema requires.
fn listed(mut value: Value) -> Value {
    if let Value::Object(object) = &mut value {
        object.insert("resultType".into(), json!("complete"));
        object.insert("ttlMs".into(), json!(0));
        object.insert("cacheScope".into(), json!("private"));
    }
    value
}

/// Stops the call the client cancelled, in the background: the relay ends it (and a handoff it waits on), and its
/// answer is dropped.
fn cancel(running: &Running, request: &Value) {
    let key = {
        let mut calls = running.calls.lock().unwrap();
        let Some(pending) = calls.get_mut(&request.to_string()) else { return };
        pending.cancelled = true;
        pending.key.clone()
    };
    std::thread::spawn(move || {
        let _ = relay::cancel(&key);
    });
}

fn call(params: &Value, client: &str, key: &str) -> ToolOutput {
    let name = params.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
    let arguments = params.get("arguments").cloned().filter(Value::is_object).unwrap_or_else(|| json!({}));
    relay::call_keyed(&ToolCallRequest { name: name.clone(), arguments }, Some(client), Some(key))
        .unwrap_or_else(|error| ToolOutput::error(format!("{name} failed: {error:#}")))
}

fn reply(out: &Mutex<std::io::Stdout>, id: Value, result: Value) {
    write(out, &json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn write(out: &Mutex<std::io::Stdout>, message: &Value) {
    let mut text = message.to_string();
    text.push('\n');
    let mut out = out.lock().unwrap();
    let _ = out.write_all(text.as_bytes()).and_then(|_| out.flush());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_flag_picks_the_surface() {
        let args = |words: &[&str]| words.iter().map(|w| (*w).to_string()).collect::<Vec<_>>();
        assert_eq!(requested_tools(&args(&[])).unwrap(), None);
        assert_eq!(requested_tools(&args(&["--tools", "plain"])).unwrap().as_deref(), Some("plain"));
        assert_eq!(requested_tools(&args(&["--tools=Execute"])).unwrap().as_deref(), Some("execute"));
        assert_eq!(requested_tools(&args(&["--other", "--tools", "all"])).unwrap().as_deref(), Some("all"));
        assert!(requested_tools(&args(&["--tools"])).is_err());
        assert!(requested_tools(&args(&["--tools", "some"])).is_err());
    }

    #[test]
    fn modern_lists_carry_the_era_fields() {
        let value = listed(json!({ "tools": [] }));
        assert_eq!(value["resultType"], "complete");
        assert_eq!(value["ttlMs"], 0);
        assert_eq!(value["cacheScope"], "private");
    }

    #[test]
    fn the_skill_file_stays_the_one_listed() {
        let mut kept = None;
        let listed = skill_entry(frozen(&mut kept, "opencode", || "listed".into()));
        // The relay answers with other instructions by the time the client reads the file.
        let read = frozen(&mut kept, "opencode", || "changed".into()).to_string();
        assert_eq!(read, "listed");
        assert_eq!(listed["resources"][0]["size"], read.len());
        assert_eq!(frozen(&mut kept, "cursor", || "other client".into()), "other client");
    }
}
