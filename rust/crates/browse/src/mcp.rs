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
use std::time::{Duration, Instant};

use browse_core::{Content, ToolCallRequest, ToolOutput};
use serde_json::{Value, json};

use crate::mcp_order::TabOrder;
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
/// The Skills extension (SEP-2640): a client that declares it gets `skill://browse/SKILL.md` via `skills/list` /
/// `skills/get` / `resources/read` and no `instructions`. Other clients get short pointer `instructions` and can
/// still read `skill://browse/SKILL.md` as a standard MCP resource.
const SKILLS: &str = "io.modelcontextprotocol/skills";
const SKILL_URI: &str = "skill://browse/SKILL.md";
const SKILL_DESCRIPTION: &str = "How to drive the user's real browser with browse: tabs, snapshots, pacing, page confirmation screens, logins, profiles, and closing tabs. Read it before using browse's tools.";
/// MCP Events (SEP-3415, 2026-07-28): push notifications when a non-blocking handoff finishes.
const EVENTS: &str = "io.modelcontextprotocol/events";
const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
const HANDOFF_EVENT: &str = "handoff.finished";
const HEARTBEAT_MS: u64 = 20_000;
/// Individual long-poll slice so `notifications/cancelled` reclaims the worker promptly while events still wake immediately.
const POLL_STEP_MS: u64 = 1_000;

#[derive(Default)]
struct Running {
    count: Mutex<usize>,
    idle: Condvar,
    /// Tool calls in flight, by their JSON-RPC id (as JSON text).
    calls: Mutex<HashMap<String, Pending>>,
    /// Active `events/stream` subscriptions, by their JSON-RPC id (as JSON text).
    streams: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Keeps calls for one tab in the order they arrived (crate::mcp_order).
    order: Arc<TabOrder>,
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
    let mut events = false;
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
                events = declares_events(capabilities);
            }
        }
        match method {
            "initialize" => {
                // The handshake is the older era's: whatever probe came before, this connection's results keep the
                // initialize shape from here on.
                modern = false;
                events = false;
                skill = None;
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
                let version = PROTOCOLS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOLS[0]);
                client = params.pointer("/clientInfo/name").and_then(Value::as_str).unwrap_or_default().to_string();
                skills = params.get("capabilities").is_some_and(declares_skills);
                let mut result = json!({
                    "protocolVersion": version,
                    "capabilities": capabilities(json!({"listChanged": false}), skills, false),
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
                    "capabilities": capabilities(json!({}), skills, events),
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
                let mut tools = relay::specs(Some(&client), tools);
                if !(modern && events) {
                    strip_async_handoff(&mut tools);
                }
                reply(&out, id, if modern { listed(json!({ "tools": tools })) } else { json!({ "tools": tools }) });
            }
            "tools/call" => {
                let (out, running, noted, client) = (out.clone(), running.clone(), noted.clone(), client.clone());
                let events_enabled = modern && events;
                *running.count.lock().unwrap() += 1;
                let key = format!("{:016x}{:016x}", crate::session::random_u64(), crate::session::random_u64());
                // Like event streams, replace a reused id. The relay key distinguishes the two workers.
                let id_key = id.to_string();
                let previous = running.calls.lock().unwrap().insert(id_key.clone(), Pending { key: key.clone(), cancelled: false });
                if let Some(previous) = previous.filter(|p| !p.cancelled) {
                    cancel_relay(previous.key);
                    running.order.wake();
                }
                // Taken here, on the reading thread, so calls for one tab keep the order they arrived in.
                let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
                let mut ticket = running.order.enqueue(name, params.get("arguments").unwrap_or(&Value::Null));
                std::thread::spawn(move || {
                    if !ticket.wait(|| is_cancelled(&running, &id_key, &key)) {
                        take_if_cancelled(&running, &id_key, &key);
                        let mut count = running.count.lock().unwrap();
                        *count -= 1;
                        running.idle.notify_all();
                        return;
                    }
                    let mut result = call(&params, &client, &key, events_enabled);
                    drop(ticket);
                    reply_call(&running, &id_key, &key, &out, || {
                        // Once per process: a notify-only install tells the agent about an update to pass on.
                        if let Some((summary, command)) = update::pending_notice()
                            && params.get("name").and_then(Value::as_str) != Some("status")
                            && !noted.swap(true, Ordering::SeqCst)
                        {
                            result.content.push(Content::Text {
                                text: format!("Note: browse has an update: {summary}. Tell the user they can run `{command}`, or ask you to run it for them."),
                            });
                        }
                        let mut value = serde_json::to_value(result).unwrap_or(Value::Null);
                        if modern && let Value::Object(object) = &mut value {
                            object.insert("resultType".into(), json!("complete"));
                        }
                        json!({ "jsonrpc": "2.0", "id": id, "result": value }).to_string()
                    });
                    let mut count = running.count.lock().unwrap();
                    *count -= 1;
                    running.idle.notify_all();
                });
            }
            "resources/list" => {
                let resources = json!([{ "uri": SKILL_URI, "name": "browse", "description": SKILL_DESCRIPTION, "mimeType": "text/markdown" }]);
                reply(&out, id, if modern { listed(json!({ "resources": resources })) } else { json!({ "resources": resources }) });
            }
            "resources/read" => match params.get("uri").and_then(Value::as_str) {
                Some(SKILL_URI) => {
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
            "events/list" if modern && events => reply(&out, id, listed(events_list())),
            "events/stream" if modern && events => match parse_stream_params(&params) {
                Ok(request) => spawn_event_stream(out.clone(), running.clone(), id, request),
                Err((code, message)) => write(&out, &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})),
            },
            "prompts/list" => reply(&out, id, if modern { listed(json!({ "prompts": [] })) } else { json!({ "prompts": [] }) }),
            _ => write(&out, &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {method}")}})),
        }
    }
    // stdin closed: cancel active event streams immediately so browse mcp exits promptly instead of waiting on long-polls,
    // and give quick tool calls a moment. The relay stops the calls of a client process that is gone.
    cancel_all_streams(&running);
    let count = running.count.lock().unwrap();
    let _ = running.idle.wait_timeout_while(count, Duration::from_secs(2), |n| *n > 0);
    Ok(())
}

/// Whether a client's capabilities declare the Skills extension.
fn declares_skills(capabilities: &Value) -> bool {
    capabilities.get("extensions").and_then(|extensions| extensions.get(SKILLS)).is_some_and(|skills| !skills.is_null())
}

/// Whether a client's capabilities declare the Events extension (SEP-3415).
fn declares_events(capabilities: &Value) -> bool {
    capabilities.get("extensions").and_then(|extensions| extensions.get(EVENTS)).is_some_and(|events| !events.is_null())
}

/// browse's capabilities: tools and resources (for `skill://browse/SKILL.md`), plus skills and/or MCP events
/// extensions when declared.
fn capabilities(tools: Value, skills: bool, events: bool) -> Value {
    let mut caps = serde_json::Map::new();
    caps.insert("tools".into(), tools);
    caps.insert("resources".into(), json!({}));
    let mut extensions = serde_json::Map::new();
    if skills {
        extensions.insert(SKILLS.into(), json!({}));
    }
    if events {
        extensions.insert(EVENTS.into(), json!({ "listChanged": false }));
    }
    if !extensions.is_empty() {
        caps.insert("extensions".into(), Value::Object(extensions));
    }
    Value::Object(caps)
}

fn events_list() -> Value {
    json!({
        "events": [{
            "name": HANDOFF_EVENT,
            "description": "Emitted when a browse handoff finishes (continued, timeout, closed, or cancelled).",
            "delivery": ["push"],
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": { "type": "integer" },
                    "handoffId": { "type": "string", "minLength": 1 },
                },
                "additionalProperties": false,
            },
            "payloadSchema": {
                "type": "object",
                "properties": {
                    "handoffId": { "type": "string" },
                    "tab": { "type": "integer" },
                    "outcome": { "type": "string", "enum": ["continued", "timeout", "closed", "cancelled"] },
                },
                "required": ["handoffId", "tab", "outcome"],
                "additionalProperties": false,
            },
        }],
    })
}

struct StreamRequest {
    tab: Option<i64>,
    handoff_id: Option<String>,
    cursor: Option<String>,
    max_age_ms: Option<u64>,
}

fn strip_async_handoff(specs: &mut [browse_core::ToolSpec]) {
    for spec in specs.iter_mut().filter(|s| s.name == "handoff") {
        if let Some(properties) = spec.input_schema.get_mut("properties").and_then(Value::as_object_mut) {
            properties.remove("wait");
        }
        if let Some(properties) = spec
            .output_schema
            .as_mut()
            .and_then(|schema| schema.get_mut("properties"))
            .and_then(Value::as_object_mut)
        {
            properties.remove("handoffId");
            properties.remove("cursor");
            if let Some(outcome) = properties.get_mut("outcome").and_then(Value::as_object_mut) {
                outcome.insert("description".into(), json!("continued, timeout, closed or cancelled"));
            }
        }
    }
}

/// Cursor advertised in `notifications/events/active`: immediately before the first replayed event so disconnecting
/// after `active` never skips undelivered backlog, or `fallback` when no events are queued to replay.
fn active_cursor_for(events: &[Value], fallback: &str) -> String {
    events
        .first()
        .and_then(|event| event["cursor"].as_str())
        .and_then(browse_relay::parse_handoff_cursor)
        .map(|(instance, seq)| browse_relay::format_handoff_cursor(instance, seq.saturating_sub(1)))
        .unwrap_or_else(|| fallback.to_string())
}

fn parse_stream_params(params: &Value) -> Result<StreamRequest, (i64, String)> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err((-32602, "name is required".into()));
    };
    if name != HANDOFF_EVENT {
        return Err((-32023, format!("Unknown event type: {name}")));
    }
    let mut tab = None;
    let mut handoff_id = None;
    match params.get("arguments") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (key, value) in map {
                match key.as_str() {
                    "tab" => match value.as_i64() {
                        Some(id) => tab = Some(id),
                        None => return Err((-32602, format!("tab must be an integer; got {value}"))),
                    },
                    "handoffId" => match value.as_str().filter(|s| !s.is_empty()) {
                        Some(id) => handoff_id = Some(id.to_string()),
                        None => return Err((-32602, "handoffId must be a non-empty string".into())),
                    },
                    other => return Err((-32602, format!("Unknown argument: {other}"))),
                }
            }
        }
        Some(_) => return Err((-32602, "arguments must be an object".into())),
    }
    let cursor = match params.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match browse_relay::parse_handoff_cursor(s) {
            Some(_) => Some(s.clone()),
            None => return Err((-32602, format!("Invalid cursor: {s}"))),
        },
        Some(_) => return Err((-32602, "cursor must be a string or null".into())),
    };
    let max_age_ms = match params.get("maxAgeMs") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64() {
            Some(ms) => Some(ms),
            None => return Err((-32602, format!("maxAgeMs must be a non-negative integer; got {value}"))),
        },
    };
    Ok(StreamRequest { tab, handoff_id, cursor, max_age_ms })
}

fn spawn_event_stream(out: Arc<Mutex<std::io::Stdout>>, running: Arc<Running>, id: Value, req: StreamRequest) {
    let key = id.to_string();
    let cancelled = Arc::new(AtomicBool::new(false));
    if let Some(previous) = running.streams.lock().unwrap().insert(key.clone(), cancelled.clone()) {
        previous.store(true, Ordering::SeqCst);
    }
    std::thread::spawn(move || {
        run_event_stream(&out, &cancelled, &id, req);
        let mut streams = running.streams.lock().unwrap();
        if streams.get(&key).is_some_and(|current| Arc::ptr_eq(current, &cancelled)) {
            streams.remove(&key);
        }
    });
}

fn run_event_stream(out: &Mutex<std::io::Stdout>, cancelled: &AtomicBool, id: &Value, req: StreamRequest) {
    let send_error = |error: anyhow::Error| {
        if !cancelled.load(Ordering::SeqCst) {
            write_stream(
                out,
                cancelled,
                &json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32603, "message": error.to_string() } }),
            );
        }
    };
    let emit_events = |events: &[Value]| -> Option<bool> {
        for event in events {
            let msg = json!({
                "jsonrpc": "2.0",
                "method": "notifications/events/event",
                "params": {
                    "eventId": event["eventId"],
                    "name": event["name"],
                    "timestamp": event["timestamp"],
                    "data": event["data"],
                    "cursor": event["cursor"],
                    "_meta": { SUBSCRIPTION_ID: id },
                },
            });
            if !write_stream(out, cancelled, &msg) {
                return None;
            }
            if req.handoff_id.is_some() {
                write_stream(out, cancelled, &json!({ "jsonrpc": "2.0", "id": id, "result": { "resultType": "complete" } }));
                return Some(true);
            }
        }
        Some(false)
    };

    // 1. Immediate non-waiting snapshot for initial cursor, truncated flag, and any already-buffered matching events.
    let initial = match relay::poll_handoff_events(
        req.cursor.as_deref(),
        req.handoff_id.as_deref(),
        req.tab,
        req.max_age_ms,
        0,
    ) {
        Ok(poll) => poll,
        Err(error) => {
            send_error(error);
            return;
        }
    };
    let mut cursor = initial["cursor"].as_str().unwrap_or_default().to_string();
    let truncated = initial["truncated"].as_bool().unwrap_or(false);
    let initial_events = initial["events"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let active_cursor = active_cursor_for(initial_events, &cursor);
    let active = json!({
        "jsonrpc": "2.0",
        "method": "notifications/events/active",
        "params": {
            "cursor": active_cursor,
            "truncated": truncated,
            "heartbeatMs": HEARTBEAT_MS,
            "_meta": { SUBSCRIPTION_ID: id },
        },
    });
    if !write_stream(out, cancelled, &active) {
        return;
    }
    let mut last_sent = Instant::now();
    if !initial_events.is_empty() {
        match emit_events(initial_events) {
            None | Some(true) => return,
            Some(false) => last_sent = Instant::now(),
        }
    }

    // 2. Long-poll loop: emit events immediately as they arrive, heartbeat every HEARTBEAT_MS when quiet.
    let heartbeat = Duration::from_millis(HEARTBEAT_MS);
    while !cancelled.load(Ordering::SeqCst) {
        let wait_ms = (heartbeat.saturating_sub(last_sent.elapsed()).as_millis() as u64).clamp(1, POLL_STEP_MS);
        let poll = match relay::poll_handoff_events(Some(&cursor), req.handoff_id.as_deref(), req.tab, None, wait_ms) {
            Ok(poll) => poll,
            Err(error) => {
                send_error(error);
                return;
            }
        };
        if cancelled.load(Ordering::SeqCst) {
            return;
        }
        if let Some(next) = poll["cursor"].as_str() {
            cursor = next.to_string();
        }
        let poll_events = poll["events"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if poll["truncated"].as_bool().unwrap_or(false) {
            let active_cursor = active_cursor_for(poll_events, &cursor);
            let resumed = json!({
                "jsonrpc": "2.0",
                "method": "notifications/events/active",
                "params": {
                    "cursor": active_cursor,
                    "truncated": true,
                    "heartbeatMs": HEARTBEAT_MS,
                    "_meta": { SUBSCRIPTION_ID: id },
                },
            });
            if !write_stream(out, cancelled, &resumed) {
                return;
            }
            last_sent = Instant::now();
        }
        if !poll_events.is_empty() {
            match emit_events(poll_events) {
                None | Some(true) => return,
                Some(false) => {
                    last_sent = Instant::now();
                    continue;
                }
            }
        }
        if last_sent.elapsed() >= heartbeat {
            let beat = json!({
                "jsonrpc": "2.0",
                "method": "notifications/events/heartbeat",
                "params": {
                    "cursor": cursor,
                    "_meta": { SUBSCRIPTION_ID: id },
                },
            });
            if !write_stream(out, cancelled, &beat) {
                return;
            }
            last_sent = Instant::now();
        }
    }
}

fn cancel_all_streams(running: &Running) {
    for (_, cancelled) in running.streams.lock().unwrap().drain() {
        cancelled.store(true, Ordering::SeqCst);
    }
}

fn write_stream<W: Write>(out: &Mutex<W>, cancelled: &AtomicBool, message: &Value) -> bool {
    let mut text = message.to_string();
    text.push('\n');
    let mut out = out.lock().unwrap();
    if cancelled.load(Ordering::SeqCst) {
        return false;
    }
    out.write_all(text.as_bytes()).and_then(|_| out.flush()).is_ok()
}

/// The skill's SKILL.md: frontmatter, then this client surface's skill body.
fn skill_file(client: &str, tools: Option<&str>) -> String {
    format!(
        "---\nname: browse\ndescription: {}\n---\n\n{}\n",
        serde_json::to_string(SKILL_DESCRIPTION).expect("skill description is a valid JSON string"),
        relay::skill(client, tools).trim_end()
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

/// Stops the call or event stream the client cancelled: a stream stops silently at once, and a tool call is ended in
/// the relay in the background (along with any handoff it waits on) with its answer dropped.
fn cancel(running: &Running, request: &Value) {
    let id = request.to_string();
    if let Some(stream) = running.streams.lock().unwrap().remove(&id) {
        stream.store(true, Ordering::SeqCst);
        return;
    }
    if let Some(key) = cancel_call(running, &id) {
        cancel_relay(key);
        running.order.wake();
    }
}

/// Whether the call was cancelled, or its id reused by a newer call.
fn is_cancelled(running: &Running, id: &str, key: &str) -> bool {
    running.calls.lock().unwrap().get(id).filter(|p| p.key == key).is_none_or(|p| p.cancelled)
}

fn cancel_call(running: &Running, id: &str) -> Option<String> {
    let mut calls = running.calls.lock().unwrap();
    let pending = calls.get_mut(id)?;
    if std::mem::replace(&mut pending.cancelled, true) {
        return None;
    }
    Some(pending.key.clone())
}

fn cancel_relay(key: String) {
    std::thread::spawn(move || {
        let _ = relay::cancel(&key);
    });
}

fn take_if_cancelled(running: &Running, id: &str, key: &str) -> bool {
    let mut calls = running.calls.lock().unwrap();
    let Some(pending) = calls.get(id).filter(|p| p.key == key) else { return true };
    if !pending.cancelled {
        return false;
    }
    calls.remove(id);
    true
}

fn reply_call(running: &Running, id: &str, key: &str, out: &Mutex<impl Write>, build: impl FnOnce() -> String) {
    if take_if_cancelled(running, id, key) {
        return;
    }
    let mut text = build();
    text.push('\n');
    // Stay cancellable through serialization and the wait for stdout, as in write_stream.
    let mut out = out.lock().unwrap();
    let send = {
        let mut calls = running.calls.lock().unwrap();
        calls.get(id).is_some_and(|p| p.key == key) && calls.remove(id).is_some_and(|p| !p.cancelled)
    };
    if send {
        let _ = out.write_all(text.as_bytes()).and_then(|_| out.flush());
    }
}

fn call(params: &Value, client: &str, key: &str, events_enabled: bool) -> ToolOutput {
    let name = params.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
    let arguments = params.get("arguments").cloned().filter(Value::is_object).unwrap_or_else(|| json!({}));
    if !events_enabled && name == "handoff" && arguments.get("wait") == Some(&Value::Bool(false)) {
        return ToolOutput::error("handoff(wait: false) requires MCP Events (io.modelcontextprotocol/events) support");
    }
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
    fn already_cancelled_call_skips_notice_and_serialization() {
        let running = Running::default();
        let out = Mutex::new(Vec::new());
        running.calls.lock().unwrap().insert("1".into(), Pending { key: "a".into(), cancelled: false });
        assert_eq!(cancel_call(&running, "1").as_deref(), Some("a"));
        assert_eq!(cancel_call(&running, "1"), None);
        reply_call(&running, "1", "a", &out, || panic!("must not consume the update notice or build a reply"));
        assert!(running.calls.lock().unwrap().is_empty());
        assert!(out.into_inner().unwrap().is_empty());
    }

    #[test]
    fn cancellation_while_stdout_is_busy_suppresses_the_reply() {
        let running = Running::default();
        let out = Mutex::new(Vec::new());
        running.calls.lock().unwrap().insert("1".into(), Pending { key: "a".into(), cancelled: false });
        let (ready, built) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let stdout = out.lock().unwrap();
            scope.spawn(|| {
                reply_call(&running, "1", "a", &out, || {
                    let text = json!({ "id": 1 }).to_string();
                    ready.send(()).unwrap();
                    text
                });
            });
            built.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(cancel_call(&running, "1").as_deref(), Some("a"));
            drop(stdout);
        });
        assert!(running.calls.lock().unwrap().is_empty());
        assert!(out.into_inner().unwrap().is_empty());
    }

    #[test]
    fn reusing_an_id_during_serialization_preserves_the_new_call() {
        let running = Running::default();
        let out = Mutex::new(Vec::new());
        running.calls.lock().unwrap().insert("1".into(), Pending { key: "a".into(), cancelled: false });
        reply_call(&running, "1", "a", &out, || {
            running.calls.lock().unwrap().insert("1".into(), Pending { key: "b".into(), cancelled: false });
            "old".into()
        });
        reply_call(&running, "1", "b", &out, || "new".into());
        assert_eq!(out.into_inner().unwrap(), b"new\n");
    }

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

    #[test]
    fn capabilities_combine_skills_and_events_cleanly() {
        assert_eq!(capabilities(json!({}), false, false), json!({ "tools": {}, "resources": {} }));
        assert_eq!(
            capabilities(json!({}), false, true),
            json!({ "tools": {}, "resources": {}, "extensions": { EVENTS: { "listChanged": false } } })
        );
        assert_eq!(
            capabilities(json!({}), true, true),
            json!({ "tools": {}, "resources": {}, "extensions": { SKILLS: {}, EVENTS: { "listChanged": false } } })
        );
    }

    #[test]
    fn stream_param_validation_checks_name_arguments_cursor_and_max_age() {
        assert!(parse_stream_params(&json!({ "name": HANDOFF_EVENT })).is_ok());
        let parsed = parse_stream_params(&json!({
            "name": HANDOFF_EVENT,
            "arguments": { "tab": 501, "handoffId": "abc" },
            "cursor": "inst1:12",
            "maxAgeMs": 3_600_000,
        }))
        .unwrap();
        assert_eq!(parsed.tab, Some(501));
        assert_eq!(parsed.handoff_id.as_deref(), Some("abc"));
        assert_eq!(parsed.cursor.as_deref(), Some("inst1:12"));
        assert_eq!(parsed.max_age_ms, Some(3_600_000));

        assert_eq!(parse_stream_params(&json!({ "name": "other.event" })).err().map(|e| e.0), Some(-32023));
        assert_eq!(parse_stream_params(&json!({})).err().map(|e| e.0), Some(-32602));
        assert_eq!(parse_stream_params(&json!({ "name": HANDOFF_EVENT, "arguments": { "extra": 1 } })).err().map(|e| e.0), Some(-32602));
        assert_eq!(parse_stream_params(&json!({ "name": HANDOFF_EVENT, "arguments": { "tab": "501" } })).err().map(|e| e.0), Some(-32602));
        assert_eq!(parse_stream_params(&json!({ "name": HANDOFF_EVENT, "arguments": { "handoffId": "" } })).err().map(|e| e.0), Some(-32602));
        assert_eq!(parse_stream_params(&json!({ "name": HANDOFF_EVENT, "cursor": "12" })).err().map(|e| e.0), Some(-32602));
        assert_eq!(parse_stream_params(&json!({ "name": HANDOFF_EVENT, "cursor": "bad" })).err().map(|e| e.0), Some(-32602));
        assert_eq!(parse_stream_params(&json!({ "name": HANDOFF_EVENT, "cursor": 42 })).err().map(|e| e.0), Some(-32602));
        assert_eq!(parse_stream_params(&json!({ "name": HANDOFF_EVENT, "maxAgeMs": -1 })).err().map(|e| e.0), Some(-32602));
        assert_eq!(parse_stream_params(&json!({ "name": HANDOFF_EVENT, "maxAgeMs": "100" })).err().map(|e| e.0), Some(-32602));
    }

    #[test]
    fn active_cursor_points_before_first_replayed_event() {
        assert_eq!(active_cursor_for(&[], "inst:20"), "inst:20");
        assert_eq!(
            active_cursor_for(&[json!({ "cursor": "inst:15" }), json!({ "cursor": "inst:16" })], "inst:20"),
            "inst:14"
        );
        assert_eq!(active_cursor_for(&[json!({ "cursor": "inst:1" })], "inst:5"), "inst:0");
    }

    #[test]
    fn write_stream_returns_false_on_write_or_flush_error() {
        struct FailWriter {
            fail_write: bool,
            fail_flush: bool,
        }
        impl Write for FailWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.fail_write {
                    Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken pipe"))
                } else {
                    Ok(buf.len())
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_flush {
                    Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken flush"))
                } else {
                    Ok(())
                }
            }
        }
        let cancelled = AtomicBool::new(false);
        assert!(!write_stream(&Mutex::new(FailWriter { fail_write: true, fail_flush: false }), &cancelled, &json!({})));
        assert!(!write_stream(&Mutex::new(FailWriter { fail_write: false, fail_flush: true }), &cancelled, &json!({})));
        assert!(write_stream(&Mutex::new(FailWriter { fail_write: false, fail_flush: false }), &cancelled, &json!({})));
    }
}
