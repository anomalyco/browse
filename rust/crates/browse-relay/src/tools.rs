//! The relay's own tools: tabs, handoff, demonstrate, status and settings.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use browse_core::{Browser as _, TabOptions, Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{Value, json};

use crate::browser::{Admitted, ScopedBrowser};
use crate::relay::{Owner, Relay, ReserveChosen};

fn json_output(value: Value) -> ToolOutput {
    ToolOutput::text(value.to_string())
}

fn string(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// A `group` argument cleaned the way `tabs new` stores it, so a long or padded label still matches its tabs.
/// A label that cleans to nothing becomes "", which matches no tab.
fn group_arg(args: &Value) -> Option<String> {
    string(args, "group").map(|g| crate::registry::clean_group(&g).unwrap_or_default())
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
}

/// The `id` of a `tabs new`: a lowercase slug like `work-mail`, never something that reads as a number.
fn chosen_id(args: &Value) -> anyhow::Result<Option<String>> {
    match args.get("id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let id = text.trim();
            if !browse_core::valid_chosen_id(id) {
                bail!("id must be a lowercase slug like `work-mail` (letters, digits and dashes, starting with a letter, at most 64 characters), not {text:?}");
            }
            Ok(Some(id.to_string()))
        }
        Some(other) => bail!("id must be a string like `work-mail`, not {other}"),
    }
}

struct TabsTool;

#[async_trait]
impl Tool for TabsTool {
    fn spec(&self) -> ToolSpec {
        let mut properties = TabOptions::schema();
        properties.insert("action".into(), json!({ "type": "string", "enum": ["list", "new", "close", "restrict"], "description": "What to do. Defaults to list." }));
        properties.insert("id".into(), json!({ "type": "string", "description": "new: an id you choose for the tab, like `work-mail` (lowercase letters, digits and dashes). Every tool takes it as `tab`. Opening with an id that already exists returns that tab without navigating it; the tab keeps the id while it stays open (a relay restart or extension reload keeps it, a browser restart loses it and the next open is a fresh tab). It closes when idle like every other agent tab unless opened with keepOpen." }));
        properties.insert("url".into(), json!({ "type": "string", "description": "new: the URL to open (else about:blank)." }));
        properties.insert("tab".into(), json!({ "type": ["integer", "string"], "description": "close: the tab to close: its numeric id, or a chosen id like `work-mail`." }));
        properties.insert("tabs".into(), json!({ "type": "array", "items": { "type": ["integer", "string"] }, "description": "close: several tabs to close, by numeric or chosen id." }));
        properties.insert("group".into(), json!({ "type": "string", "description": "new: the new tab's group label; it opens in the window where that group's tabs are, also after the user moves them. list: only that group's tabs. close: close every tab opened with that group (and their popups)." }));
        properties.insert("idleMinutes".into(), json!({ "type": "number", "minimum": 0, "description": "close: only tabs no call used for this long. It narrows tab, tabs or group; it doesn't pick tabs on its own." }));
        ToolSpec {
            name: "tabs".into(),
            description: "List, open or close tabs. Tabs are the handle every other tool takes as `tab`. `list` returns every agent tab and every tab the user lent (tab id, id when one was chosen, url, title, group, options, lent, lastUsed, busy, handoff, browser and window: the browser window it is in, to tell which tabs share one). `handoff` is there while a call in that tab waits on the user: it has `handoffId`, the message shown to them and when it started (`startedAt`). An id or group from that list tells you which tabs you opened; use only those unless the user asks you to touch another. `new` opens a background tab (at `url`, else about:blank), waits for it to load and returns its `tab` id; `navigate` without `tab` does the same. Give it an `id` like `work-mail` to name the tab yourself: opening that id again returns the tab it already names, without navigating it, and the id lasts while the tab is open (a relay restart or extension reload keeps it; a browser restart loses it, and opening the id again is a fresh tab). Use it as `tab` in every tool. `keepOpen: true` keeps the tab until an agent or the user closes it, instead of idle cleanup. `close` needs explicit tabs: `tab`, `tabs` or a whole `group`; a lent tab is given back to the user instead of closed. Tabs open in the background and never take focus from the user; close the ones you opened when you're done.\n\n`restrict` narrows the sites an open tab may load, including a tab the user lent: pass `tab` and `allowedOrigins`. A tab without a list gets this one; a tab with a list only takes entries it already allows, never more. It is refused when the tab's current page is outside the new list, so setting it never moves the page. Afterwards every navigation in the tab is checked, the user's own included: a load outside the list is stopped, or sent to about:blank once it committed. The list lasts while the tab is open (a lent tab drops it when the user takes it back); tabs and popups it already opened keep theirs. Widening still means asking the user and opening a new tab with navigate.".into(),
            input_schema: object(Value::Object(properties), &[]),
            output_schema: Some(browse_core::output_schema(json!({ "tabs": { "type": "array", "description": "list: your tabs and the ones the user lent" }, "tab": { "type": "integer", "description": "new: the tab id" }, "browser": { "type": "string", "description": "new: the browser id" }, "url": { "type": "string" }, "title": { "type": "string" }, "window": { "type": "integer", "description": "the browser window the tab is in" }, "existed": { "type": "boolean" }, "closed": { "type": "array" } }), &[])),
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        let scoped = ScopedBrowser::of(&*ctx.browser)?;
        let relay = scoped.relay();
        let action = string(&args, "action").unwrap_or_else(|| "list".into());
        match action.as_str() {
            "list" => {
                let browser = string(&args, "browser");
                let hosted = browser.as_deref().filter(|name| crate::config::is_reserved_name(name));
                let pane = hosted.and_then(|_| relay.st().pane_entry(scoped.caller()));
                if pane.is_none() && (browser.is_some() || !relay.pane_default_for(scoped.caller()) || relay.st().tabs.away_browser_keys().next().is_some()) {
                    relay.await_tabs_list(browser.as_deref()).await;
                }
                let selected = match browser.as_deref() {
                    Some(_) if pane.is_some() => pane.map(|entry| (entry.key.clone(), entry.id.clone())),
                    Some(name) => {
                        let Some(target) = relay.st().browser_by_name(name) else {
                            return Ok(json_output(json!({ "tabs": [] })));
                        };
                        Some(match target {
                            crate::browser::BrowserRef::Extension(link) => (link.key.clone(), link.id.clone()),
                            crate::browser::BrowserRef::Direct(driver) => (driver.key.clone(), driver.id.clone()),
                        })
                    }
                    None => None,
                };
                let browser_key = selected.as_ref().map(|(key, _)| key.as_str());
                let browser_id = selected.as_ref().map(|(_, id)| id.as_str());
                refresh_titles(&scoped, browser_key).await;
                let group = group_arg(&args);
                let tabs: Vec<_> = scoped
                    .tab_infos()
                    .into_iter()
                    .filter(|t| (group.is_none() || t.options.group == group) && (browser_id.is_none() || t.options.browser.as_deref() == browser_id))
                    .collect();
                let windows = relay.tab_windows(&tabs.iter().map(|t| t.tab).collect::<Vec<_>>()).await;
                let tabs = tabs
                    .into_iter()
                    .map(|info| {
                        let tab = info.tab;
                        let mut value = serde_json::to_value(info)?;
                        if let Some(window) = windows.get(&tab) {
                            value["window"] = (*window).into();
                        }
                        Ok(value)
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok(json_output(json!({ "tabs": tabs })))
            }
            "new" => {
                let chosen = chosen_id(&args)?;
                let options = Relay::normalize_options(&TabOptions::from_args(&args)?)?;
                let url = string(&args, "url");
                scoped.prepare_open(options.browser.as_deref(), url.as_deref()).await;
                let mut reservation = None;
                if let Some(id) = &chosen {
                    match relay.claim_chosen(scoped.caller(), id, url.as_deref(), &options).await? {
                        Ok(claim) => reservation = Some(claim),
                        Err(ReserveChosen::Live(tab)) => {
                            let tab = scoped.admitted(tab)?;
                            let changed = args.get("keepOpen").is_some_and(|v| !v.is_null()) && relay.set_keep_open(tab.id(), options.keep_open);
                            if changed {
                                // The call touched the tab: a warning from changing keepOpen comes back in its result.
                                relay.note_call_tab(tab);
                            }
                            let tab = tab.id();
                            let st = relay.st();
                            let info = relay.tab_info(&st, tab).context("The tab went away")?;
                            let mut value = serde_json::to_value(info)?;
                            value["existed"] = true.into();
                            let note = if changed {
                                format!("Tab {id} already existed, so browse didn't navigate it; keepOpen is now {}.", if options.keep_open { "on" } else { "off" })
                            } else {
                                format!("Tab {id} already existed, so browse didn't navigate it.")
                            };
                            value["note"] = note.into();
                            return Ok(json_output(value));
                        }
                        Err(ReserveChosen::Away(_)) => {
                            bail!("`{id}` is in a browser that isn't connected right now. Open that browser and try again; browse gives the tab back when it reconnects.");
                        }
                        Err(ReserveChosen::Busy | ReserveChosen::Reserved(_)) => {
                            bail!("{id} is being opened by another call. Try again in a moment.");
                        }
                    }
                }
                let claim = reservation.as_ref().and_then(|r| r.chosen());
                let route = reservation.as_mut().and_then(|r| r.route());
                let opened = relay.create_tab_for(scoped.caller(), url.as_deref(), &options, None, claim, route).await;
                drop(reservation);
                let admitted = scoped.admit_opened(opened?).await?;
                let tab = admitted.id();
                let info = {
                    let st = relay.st();
                    relay.tab_info(&st, tab).context("The tab went away")?
                };
                if let Some(id) = &chosen
                    && info.chosen.as_deref() != Some(id.as_str())
                {
                    return Err(crate::relay::chosen_lost_error(id));
                }
                relay.note_call_tab(admitted);
                let mut value = serde_json::to_value(info)?;
                if let Some(window) = relay.tab_windows(&[tab]).await.get(&tab) {
                    value["window"] = (*window).into();
                }
                Ok(json_output(value))
            }
            "close" => close_tabs(&scoped, &args).await,
            "restrict" => restrict_tab(&scoped, &ctx, &args).await,
            other if relay.lab_on_anywhere(RESTRICT_LAB) => bail!("Unknown action {other:?}: use list, new, close or restrict"),
            other => bail!("Unknown action {other:?}: use list, new or close"),
        }
    }
}

/// The Labs feature `tabs restrict` belongs to (`crate::settings::LAB_ACTIONS`).
const RESTRICT_LAB: &str = browse_core::features_gen::LAB_RESTRICT_TABS;
const RESTRICT_OFF: &str = "Narrowing an open tab's allowed sites is a browse Labs feature and it's off in this browser. The user can turn on \"Narrow an open tab's sites\" under labs on the browse extension's options page.";

/// `tabs restrict`: gives an open tab a narrower allowlist (or a first one), never a wider one, and only when the
/// page it shows now stays allowed.
async fn restrict_tab(scoped: &ScopedBrowser, ctx: &ToolContext, args: &Value) -> anyhow::Result<ToolOutput> {
    let relay = scoped.relay();
    let Some(raw) = args.get("tab").filter(|v| !v.is_null()) else { bail!("restrict needs the tab to narrow: pass tab") };
    let admitted = scoped.usable(picked_tab(scoped, raw).await?).await?;
    let tab = admitted.id();
    let (target_id, direct, attachment_epoch, nav_seq, current) = {
        let st = relay.st();
        let entry = st.table_of(tab).get(&tab).context("The tab went away")?;
        (entry.target_id().to_string(), entry.is_direct(), entry.attachment_epoch, entry.nav_seq, entry.options.clone())
    };
    if !ctx.browser.lab_enabled(tab, RESTRICT_LAB).await {
        bail!("{RESTRICT_OFF}");
    }
    let given = TabOptions::from_args(args)?.allowed_origins.unwrap_or_default();
    let patterns = crate::domain::normalize_origin_patterns(&given).map_err(|e| anyhow!(e))?;
    if patterns.is_empty() {
        bail!("restrict needs allowedOrigins: the hosts or origins the tab may still load, like [\"example.com\"]");
    }
    let new_rules = crate::domain::parse_origin_patterns(&patterns).map_err(|e| anyhow!(e))?;
    crate::domain::check_narrower(crate::observe::rules(&current).as_deref(), &new_rules).map_err(|e| anyhow!("browse didn't narrow tab {tab}: {e}"))?;
    let (url, title) = fresh_tab_page(relay, tab, direct, &target_id)
        .await
        .with_context(|| format!("browse didn't narrow tab {tab}: could not verify the tab's current URL. Try again."))?;
    let info = {
        let mut st = relay.st();
        let changed_phase = st.table_of(tab).is_closing(tab) || st.table_of(tab).is_crashed(tab);
        let entry = st.table_of_mut(tab).get_mut(&tab).context("The tab went away")?;
        // A reconnect can restore the very same tab, and a navigation can return to the same URL.
        if changed_phase || entry.target_id() != target_id || entry.attachment_epoch != attachment_epoch || entry.nav_seq != nav_seq {
            bail!("Tab {tab} changed while browse checked it. Try again.");
        }
        if entry.options.allowed_origins != current.allowed_origins {
            bail!("Tab {tab}'s allowed origins changed while browse checked them. Try again.");
        }
        entry.set_url(url);
        if let Some(title) = title {
            entry.title = title;
        }
        if let crate::domain::UrlDecision::Refused(reason) = crate::domain::check_url(&entry.url, &new_rules, false) {
            bail!("browse didn't narrow tab {tab}: its current page is outside the new list ({reason}), and narrowing never navigates a page away. Include the page's site, or ask the user.");
        }
        entry.options.allowed_origins = Some(patterns);
        relay.tab_info(&st, tab).context("The tab went away")?
    };
    relay.note_call_tab(admitted);
    relay.schedule_persist();
    Ok(json_output(serde_json::to_value(info)?))
}

/// Unlike `tabs list`, narrowing needs a browser answer even when the debugger is detached.
pub(crate) async fn fresh_tab_page(relay: &Relay, tab: i64, direct: bool, target_id: &str) -> Option<(String, Option<String>)> {
    if direct {
        let (url, title) = crate::drivers::direct_page_info(relay, tab).await;
        return Some((url.filter(|url| !url.is_empty())?, title));
    }
    if let Ok(result) = relay.debugger(tab, None, "Target.getTargetInfo", json!({}), Some(Duration::from_secs(2))).await {
        let info = &result["targetInfo"];
        if info["targetId"].as_str().is_some_and(|id| id != target_id) {
            return None;
        }
        if let Some(url) = info["url"].as_str().filter(|url| !url.is_empty()) {
            return Some((url.to_string(), info["title"].as_str().map(str::to_string)));
        }
    }
    let (url, title) = relay.tab_pages(&[tab]).await.remove(&tab)?;
    Some((url, Some(title)))
}

/// Brings the tabs' URLs and titles up to date from the browser, briefly.
async fn refresh_titles(scoped: &ScopedBrowser, browser_key: Option<&str>) {
    let relay = scoped.relay();
    crate::drivers::refresh_direct_titles(relay, scoped.caller(), browser_key).await;
    let tabs: Vec<i64> = relay
        .st()
        .tabs
        .values()
        .filter(|t| !t.is_direct() && browser_key.is_none_or(|key| t.link_key() == key))
        .map(|t| t.id())
        .collect();
    let lookups = tabs.into_iter().map(|tab| async move { (tab, relay.debugger(tab, None, "Target.getTargetInfo", json!({}), Some(Duration::from_secs(2))).await) });
    let mut unanswered = Vec::new();
    for (tab, result) in futures_util::future::join_all(lookups).await {
        let Ok(result) = result else {
            unanswered.push(tab);
            continue;
        };
        if let Some(entry) = relay.st().tabs.get_mut(&tab) {
            // A tab on another extension's page reports no url; keep the one browse last knew.
            if let Some(url) = result["targetInfo"]["url"].as_str().filter(|url| !url.is_empty()) {
                entry.set_url(url.to_string());
            }
            if let Some(title) = result["targetInfo"]["title"].as_str() {
                entry.title = title.to_string();
            }
        }
    }
    // A tab whose debugger is detached (a password manager's prompt during a handoff) can't answer through CDP and
    // sends no navigation events; the browser's tab list still knows where it is, without attaching again.
    if unanswered.is_empty() {
        return;
    }
    for (tab, (url, title)) in relay.tab_pages(&unanswered).await {
        if let Some(entry) = relay.st().tabs.get_mut(&tab) {
            entry.set_url(url);
            entry.title = title;
        }
    }
}

/// A `tab` or `tabs` entry: the numeric id (possibly sent as a digit string), or a chosen id like `work-mail`.
async fn picked_tab(scoped: &ScopedBrowser, value: &Value) -> anyhow::Result<i64> {
    match browse_core::tab_argument(value)? {
        browse_core::TabArg::Id(tab) => Ok(tab),
        browse_core::TabArg::Chosen(chosen) => scoped.await_chosen(&chosen).await,
    }
}

async fn close_tabs(scoped: &ScopedBrowser, args: &Value) -> anyhow::Result<ToolOutput> {
    let relay = scoped.relay();
    let mut picked: Vec<i64> = Vec::new();
    if let Some(tab) = args.get("tab").filter(|v| !v.is_null()) {
        picked.push(picked_tab(scoped, tab).await?);
    }
    match args.get("tabs") {
        None | Some(Value::Null) => {}
        Some(Value::Array(list)) => {
            for tab in list.iter().filter(|v| !v.is_null()) {
                picked.push(picked_tab(scoped, tab).await?);
            }
        }
        Some(other) => bail!("tabs must be an array of tab ids, not {other}"),
    }
    let group = group_arg(args);
    let idle = match args.get("idleMinutes") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let minutes = value
                .as_f64()
                .filter(|m| m.is_finite() && *m >= 0.0)
                .with_context(|| format!("idleMinutes must be a number of minutes, 0 or more; got {value}"))?;
            let limit = Duration::try_from_secs_f64(minutes * 60.0).map_err(|_| anyhow!("idleMinutes is too large; got {value}"))?;
            Some(limit)
        }
    };
    if picked.is_empty() && group.is_none() {
        bail!("Say which tabs to close: tab, tabs or group (idleMinutes only narrows the set).");
    }
    let mut forgotten = Vec::new();
    {
        let mut st = relay.st();
        if let Some(group) = &group {
            let mut members: Vec<i64> = st.visible_tables(scoped.caller()).flat_map(|table| table.values()).filter(|t| t.owner == Owner::Relay && t.options.group.as_ref() == Some(group)).map(|t| t.id()).collect();
            members.sort();
            picked.extend(members);
            // Tabs of the group whose browser is away close when it comes back. Skip them when narrowing by
            // idleMinutes because an away tab's idle duration is unknown (and keep_open tabs must be spared).
            if idle.is_none() {
                forgotten.extend(st.tabs.tombstone_away_group(group));
            }
        }
        if let Some(limit) = idle {
            picked.retain(|tab| {
                scoped.admit_in(&st, *tab).is_some()
                    && st.table_of(*tab).get(tab).is_some_and(|t| !t.options.keep_open && t.last_used.elapsed() >= limit)
                    && !st.table_of(*tab).has_handoff(*tab)
                    && !st.tab_work_busy(*tab)
            });
        }
    }
    picked.dedup();
    if !forgotten.is_empty() {
        relay.schedule_persist();
        relay.browsers_changed();
    }
    let (mut closed, mut released, mut failed) = (forgotten, Vec::new(), Vec::new());
    for tab in picked {
        if let Err(error) = scoped.usable(tab).await {
            failed.push(json!({ "tab": tab, "error": error.to_string() }));
            continue;
        }
        match tokio::time::timeout(Duration::from_secs(10), relay.close_or_release(tab)).await {
            Ok(Ok("released")) => released.push(tab),
            Ok(Ok(_)) => closed.push(tab),
            Ok(Err(error)) => failed.push(json!({ "tab": tab, "error": error.to_string() })),
            Err(_) => failed.push(json!({ "tab": tab, "error": "the browser didn't close it within 10 s" })),
        }
    }
    let mut output = json!({ "closed": closed });
    if !released.is_empty() {
        output["released"] = json!(released);
        output["note"] = "Lent tabs are given back to the user, not closed.".into();
    }
    let error = !failed.is_empty() && closed.is_empty() && released.is_empty();
    if !failed.is_empty() {
        output["failed"] = json!(failed);
    }
    Ok(ToolOutput { is_error: error, ..json_output(output) })
}

/// Maximum `timeoutSeconds` (~24.8 days): keeps the timeout in milliseconds within `i32::MAX` so neither the
/// epoch-ms deadline nor the in-page handoff card's `setTimeout` delay overflows.
const MAX_HANDOFF_TIMEOUT_SECS: u64 = i32::MAX as u64 / 1_000;

fn handoff_timeout_with_default(args: &Value, default: Duration) -> anyhow::Result<Duration> {
    match args.get("timeoutSeconds") {
        None | Some(Value::Null) => Ok(default),
        Some(value) => match value.as_u64().filter(|s| *s > 0) {
            Some(seconds) if seconds <= MAX_HANDOFF_TIMEOUT_SECS => Ok(Duration::from_secs(seconds)),
            Some(_) => bail!("timeoutSeconds must be at most {MAX_HANDOFF_TIMEOUT_SECS} (it defaults to {}); got {value}", default.as_secs()),
            None => bail!("timeoutSeconds must be a whole number of seconds, at least 1 (it defaults to {}); got {value}", default.as_secs()),
        },
    }
}

fn handoff_timeout(args: &Value) -> anyhow::Result<Duration> {
    handoff_timeout_with_default(args, crate::presentation::DEFAULT_HANDOFF_TIMEOUT)
}

fn handoff_schema(message: &str) -> Value {
    object(
        json!({
            "message": { "type": "string", "description": message },
            "tab": browse_core::tab_schema(),
            "timeoutSeconds": { "type": "integer", "minimum": 1, "description": "How long to wait for the user. Defaults to 600." },
        }),
        &["message", "tab"],
    )
}

/// The tab a handoff or demonstration runs in, checked and noted as the call's.
async fn handoff_tab(scoped: &ScopedBrowser, args: &Value) -> anyhow::Result<Admitted> {
    let admitted = scoped.usable(browse_core::require_tab(args)?).await?;
    scoped.relay().note_call_tab(admitted);
    Ok(admitted)
}

enum HandoffCall {
    Start { message: String, timeout: Duration, wait: bool },
    Cancel { handoff_id: Option<String> },
}

impl HandoffCall {
    fn parse(args: &Value) -> anyhow::Result<Self> {
        let action = match args.get("action") {
            None => "start",
            Some(Value::String(action)) => action.as_str(),
            Some(other) => bail!("action must be \"start\" or \"cancel\"; got {other}"),
        };
        let handoff_id = match args.get("handoffId") {
            None => None,
            Some(Value::String(raw)) => {
                let id = raw.trim();
                if id.is_empty() {
                    bail!("handoffId must be a non-empty string");
                }
                Some(id.to_string())
            }
            Some(other) => bail!("handoffId must be a string; got {other}"),
        };
        match action {
            "start" => {
                if handoff_id.is_some() {
                    bail!("handoffId is only valid with action \"cancel\"");
                }
                let message = string(args, "message").context("message is required")?;
                let wait = match args.get("wait") {
                    None | Some(Value::Null) => true,
                    Some(Value::Bool(value)) => *value,
                    Some(other) => bail!("wait must be a boolean; got {other}"),
                };
                let default_timeout = if wait {
                    crate::presentation::DEFAULT_HANDOFF_TIMEOUT
                } else {
                    crate::presentation::DEFAULT_ASYNC_HANDOFF_TIMEOUT
                };
                let timeout = handoff_timeout_with_default(args, default_timeout)?;
                Ok(Self::Start { message, timeout, wait })
            }
            "cancel" => Ok(Self::Cancel { handoff_id }),
            other => bail!("action must be \"start\" or \"cancel\"; got {other:?}"),
        }
    }
}

struct HandoffTool;

#[async_trait]
impl Tool for HandoffTool {
    fn spec(&self) -> ToolSpec {
        let schema = object(
            json!({
                "action": { "type": "string", "enum": ["start", "cancel"], "description": "What to do. Defaults to start." },
                "tab": browse_core::tab_schema(),
                "message": { "type": "string", "description": "start: What the user should do, in one or two plain sentences, e.g. \"Sign in to GitHub, then click Continue.\"" },
                "timeoutSeconds": { "type": "integer", "minimum": 1, "description": "start: How long to wait for the user. Defaults to 600." },
                "wait": {
                    "type": "boolean",
                    "description": "start: Wait until the user finishes (default true). Pass false to return immediately with handoffId and listen for the handoff.finished MCP event with that handoffId (default timeout 900s).",
                },
                "handoffId": {
                    "type": "string",
                    "description": "cancel: only cancel this handoff (from handoff or tabs); errors if a different handoff is waiting.",
                },
            }),
            &["tab"],
        );
        ToolSpec {
            name: "handoff".into(),
            description: "Ask the user to do something in a tab only a person can do (a login or 2FA you have no credentials or codes for, a passkey, a payment confirmation, or a captcha you couldn't clear) and wait until they finish. The tab shows a card with your message and a Continue button (the browse toolbar button also continues). Returns `outcome`: continued, timeout, closed (the tab went away) or cancelled. For a captcha, try solving it first before handing off. Re-read the page afterwards: it has probably changed. Pass `action: \"cancel\"` to withdraw a waiting handoff: it removes the card, leaves the page untouched, unlocks input, and emits `outcome: \"cancelled\"` (never `\"continued\"` — only the user's real click returns `\"continued\"`), returning `\"none\"` when nothing is waiting or the winning outcome if `handoffId` already finished.".into(),
            input_schema: schema,
            output_schema: Some(browse_core::output_schema(
                json!({
                    "outcome": { "type": "string", "description": "continued, timeout, closed, cancelled, waiting (when wait is false), or none (when cancel finds nothing waiting)" },
                    "tab": { "type": "integer", "description": "The tab id the handoff ran in" },
                    "handoffId": { "type": "string", "description": "Set when wait is false (pass to the handoff.finished event stream) or when cancel matches a waiting or finished handoff" },
                    "cursor": { "type": "string", "description": "Set when wait is false; starting cursor for the handoff.finished event stream" },
                }),
                &["outcome"],
            )),
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        let scoped = ScopedBrowser::of(&*ctx.browser)?;
        let relay = scoped.relay();
        match HandoffCall::parse(&args)? {
            HandoffCall::Start { message, timeout, wait } => {
                let tab = handoff_tab(&scoped, &args).await?.id();
                if !wait {
                    let started = relay.start_handoff(tab, &message, timeout, None).await?;
                    return Ok(json_output(json!({
                        "outcome": "waiting",
                        "handoffId": started.id,
                        "tab": tab,
                        "cursor": started.cursor,
                    })));
                }
                let result = relay.run_handoff(tab, &message, timeout).await?;
                let output = json!({ "outcome": result.outcome, "tab": tab });
                Ok(if result.outcome == "continued" { json_output(output) } else { ToolOutput { is_error: true, ..json_output(output) } })
            }
            HandoffCall::Cancel { handoff_id } => {
                let admitted = scoped.admitted(browse_core::require_tab(&args)?)?;
                let tab = admitted.id();
                relay.note_call_tab(admitted);
                let output = match relay.cancel_admitted_handoff(admitted, handoff_id.as_deref()).await? {
                    crate::presentation::CancelHandoff::Cancelled { id, outcome } => {
                        json!({ "outcome": outcome, "tab": tab, "handoffId": id })
                    }
                    crate::presentation::CancelHandoff::AlreadyFinished { id, outcome } => {
                        json!({ "outcome": outcome, "tab": tab, "handoffId": id })
                    }
                    crate::presentation::CancelHandoff::NoneWaiting => {
                        json!({ "outcome": "none", "tab": tab })
                    }
                };
                Ok(json_output(output))
            }
        }
    }
}

struct DemonstrateTool;

#[async_trait]
impl Tool for DemonstrateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "demonstrate".into(),
            description: "Ask the user to show you a flow in a tab, recording what they do until they click Continue: clicks (with a CSS selector, role and name), fills (password values are never recorded), checkbox and select changes, and navigations. Use it when you can't find how to do something and the user can show you. Returns `steps` (structured) and `summary` (one line each) to repeat with the page tools.".into(),
            input_schema: handoff_schema("What the user should demonstrate, e.g. \"Show me how to export the report, then click Continue.\""),
            output_schema: Some(browse_core::output_schema(json!({ "outcome": { "type": "string" }, "steps": { "type": "array" }, "summary": { "type": "array" } }), &["outcome"])),
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        let scoped = ScopedBrowser::of(&*ctx.browser)?;
        let message = string(&args, "message").unwrap_or_default();
        let timeout = handoff_timeout(&args)?;
        let tab = handoff_tab(&scoped, &args).await?;
        let result = crate::demonstrate::demonstrate(&scoped, tab, &message, timeout).await?;
        let failed = result["outcome"] != "continued";
        Ok(ToolOutput { is_error: failed, ..json_output(result) })
    }
}

struct StatusTool;

#[async_trait]
impl Tool for StatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "status".into(),
            description: "Report the relay, the connected browsers (ids to pass as `browser` when opening a tab), pairing state and what to do when no browser is connected (`nextStep`), and the tabs you can use.".into(),
            input_schema: object(json!({}), &[]),
            output_schema: Some(browse_core::output_schema(json!({ "connected": { "type": "boolean" }, "pairingState": { "type": "string" }, "nextStep": { "description": "What to do when no browser is connected, or null" }, "tabs": { "type": "array" } }), &["connected"])),
        }
    }

    async fn call(&self, ctx: ToolContext, _args: Value) -> anyhow::Result<ToolOutput> {
        let scoped = ScopedBrowser::of(&*ctx.browser)?;
        let relay = scoped.relay();
        let extension = scoped.status();
        Ok(json_output(json!({
            // Any browser, the extension or one driven directly; `extension.connected` is the extension's alone.
            "connected": extension["browserConnected"],
            "pairingState": extension["pairingState"],
            "nextStep": extension.get("nextStep"),
            "relay": {
                "version": relay.version,
                "endpoint": format!("http://127.0.0.1:{}", relay.port),
                "instanceId": relay.instance_id,
                "startedAt": relay.started_at,
                "pid": std::process::id(),
            },
            "extension": extension,
            "tabs": scoped.tab_summaries(),
            "autoUpdate": relay.auto_update_status(),
        })))
    }
}

struct SettingsTool;

#[async_trait]
impl Tool for SettingsTool {
    fn spec(&self) -> ToolSpec {
        let mut properties = serde_json::Map::new();
        for key in crate::settings::AGENT_KEYS {
            let spec = crate::settings::spec(key).unwrap();
            let schema = if key == "idleMinutes" {
                json!({ "anyOf": [{ "type": "integer", "enum": [10, 30, 60] }, { "type": "string", "enum": ["never"] }], "description": spec.label })
            } else {
                json!({ "type": "string", "enum": spec.values, "description": spec.label })
            };
            properties.insert(key.into(), schema);
        }
        ToolSpec {
            name: "settings".into(),
            description: format!(
                "Read or change the user's browse settings from the extension's options page: where agent tabs open (window), how they're grouped (grouping), whether browse collapses their groups by itself (groupCollapse), when untouched agent tabs close (idleMinutes), human-like input (humanInput), muting agent tabs (muteTabs) and handoff notifications (handoffNotifications). Use it only when the user asks to change how browse behaves. Without `set` it returns each setting's stored value, the value in effect and the relay environment variable that overrides it, if any. With `set` it validates every value, applies the change at once and returns what changed: tell the user what you changed. Security switches ({}) are environment-only and can't be read or changed here.",
                crate::settings::SECURITY_VARIABLES.join(", ")
            ),
            input_schema: object(json!({ "set": { "type": "object", "description": "Settings to change; omit to only read them.", "properties": properties, "additionalProperties": false } }), &[]),
            output_schema: Some(browse_core::output_schema(json!({ "settings": { "type": "object" } }), &["settings"])),
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        let scoped = ScopedBrowser::of(&*ctx.browser)?;
        let relay = scoped.relay();
        let link = {
            let st = relay.st();
            if let Some(link) = st.default_link().filter(|l| l.connected()) {
                link
            } else if let Some(name) = &st.preferred_browser {
                bail!("Can't read or change settings for preferred browser \"{name}\". It needs a connected browse Chrome extension. {}", st.connected_browsers());
            } else if st.any_connected() {
                bail!(
                    "These settings belong to the browse Chrome extension, which isn't connected. {} For directly driven browsers, set the relay's environment instead: OPENCODE_BROWSER_HUMAN_INPUT (human-like input on/off), OPENCODE_BROWSER_IDLE_TAB_TTL_MS (idle tab cleanup), and the security switches ({}).",
                    st.connected_browsers(),
                    crate::settings::SECURITY_VARIABLES.join(", ")
                );
            } else if st.pane_of(scoped.caller()).is_some() {
                bail!("These settings belong to the browse Chrome extension, which isn't connected, and don't apply to the in-app browser. For human-like input there, set OPENCODE_BROWSER_HUMAN_INPUT on the relay.");
            } else {
                bail!("The browse extension isn't connected, so its settings can't be read or changed. Ask the user to open the browser with the extension; its options page shows whether it's connected.");
            }
        };
        let read = |answer: Result<Value, crate::link::RpcError>| -> anyhow::Result<Vec<(String, String)>> {
            let answer = answer.map_err(|error| match error.to_string() {
                text if text.contains("Invalid extension command") => anyhow!("The connected browse extension is too old to read or change settings from here. Update it, or change them on its options page."),
                text => anyhow!(text),
            })?;
            crate::settings::from_extension(&answer).map_err(|e| anyhow!(e))
        };
        let before = read(relay.ext_link(&link, "settings.get", Value::Null).await)?;
        let Some(set) = args.get("set").filter(|v| !v.is_null()) else {
            return Ok(json_output(json!({ "settings": crate::settings::report(&before), "note": crate::settings::security_note() })));
        };
        let requested = crate::settings::parse_changes(set).map_err(|e| anyhow!(e))?;
        let fixed: Vec<&str> = crate::settings::overrides().iter().map(|(k, _, _)| *k).collect();
        let writable: Vec<(String, String)> = requested.iter().filter(|(k, _)| !fixed.contains(&k.as_str())).cloned().collect();
        let after = if writable.is_empty() {
            before.clone()
        } else {
            let after = read(relay.ext_link(&link, "settings.set", json!({ "values": crate::settings::to_extension(&writable) })).await)?;
            if link.idle_ttl().is_some() {
                link.set_idle_ttl(crate::settings::idle_ttl(&after));
            }
            after
        };
        crate::rlog!("settings.set", changes = writable.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>().join(","));
        Ok(json_output(crate::settings::describe_changes(&before, &after, &requested)))
    }
}

/// The relay's tools. They find the relay through the call's browser, so they only work in the relay `serve` runs.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(StatusTool),
        Arc::new(TabsTool),
        Arc::new(HandoffTool),
        Arc::new(DemonstrateTool),
        Arc::new(SettingsTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use crate::registry::PersistedTab;
    use crate::relay::{KnownOwner, RelayConfig};
    use browse_core::{Content, TabState};

    #[test]
    fn group_arg_matches_the_stored_label() {
        let long = "Compare the refund policies of the three airlines for the March trip";
        let stored = crate::registry::clean_group(long);
        assert_eq!(group_arg(&json!({ "group": long })), stored);
        assert_eq!(group_arg(&json!({ "group": "  orw-x \n" })).as_deref(), Some("orw-x"));
        assert_eq!(group_arg(&json!({ "group": "\u{7}" })).as_deref(), Some(""));
        assert_eq!(group_arg(&json!({})), None);
    }

    fn output_json(output: &ToolOutput) -> Value {
        let text = output
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        serde_json::from_str(&text).expect("json tool output")
    }

    #[tokio::test]
    async fn close_tabs_group_spares_lent_and_idle_away_tabs() {
        let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-close-away-{}", browse_core::rand::random_hex(6))));
        let relay = Relay::new(RelayConfig {
            paths: paths.clone(),
            configured_port: 0,
            port: 0,
            host: "127.0.0.1".into(),
            version: "0".into(),
            build_id: String::new(),
            auto_update: None,
            firefox: None,
            installed: None,
            profile_names: None,
        })
        .unwrap();

        let grp = |keep_open: bool| TabOptions { group: Some("g".into()), keep_open, ..TabOptions::default() };
        {
            let mut st = relay.st();
            assert!(st.tabs.insert_reconnect(
                "T1".into(),
                KnownOwner {
                    tab: 1,
                    owner: Owner::Relay,
                    browser: "b1".into(),
                    options: grp(false),
                    opener: None,
                    state: Arc::new(TabState::default()),
                    created_at: String::new(),
                    chosen: None,
                },
            ));
            assert!(st.tabs.insert_reconnect(
                "T2".into(),
                KnownOwner {
                    tab: 2,
                    owner: Owner::Relay,
                    browser: "b1".into(),
                    options: grp(true),
                    opener: None,
                    state: Arc::new(TabState::default()),
                    created_at: String::new(),
                    chosen: None,
                },
            ));
            assert!(st.tabs.insert_restorable(PersistedTab {
                tab: 3,
                local_tab: Some(3),
                target_id: "T3".into(),
                browser_key: "b1".into(),
                opener: None,
                options: grp(false),
                created_at: String::new(),
                chosen: None,
                lent: false,
            }));
            assert!(st.tabs.insert_restorable(PersistedTab {
                tab: 4,
                local_tab: Some(4),
                target_id: "T4".into(),
                browser_key: "b1".into(),
                opener: None,
                options: grp(false),
                created_at: String::new(),
                chosen: None,
                lent: true,
            }));
        }

        // With idleMinutes, away tabs (including keep_open) are spared because their idle duration is unknown.
        let scoped = ScopedBrowser::new(relay.clone(), crate::relay::Caller::Shared);
        let idle_out = close_tabs(&scoped, &json!({ "group": "g", "idleMinutes": 60 })).await.unwrap();
        assert!(!idle_out.is_error);
        assert_eq!(output_json(&idle_out)["closed"], json!([]));
        {
            let st = relay.st();
            for (tab, target) in [(1, "T1"), (2, "T2"), (3, "T3"), (4, "T4")] {
                assert!(st.tabs.is_away(tab) && !st.tabs.is_tombstoned("b1", target));
            }
        }

        // Without idleMinutes, relay-owned away tabs are tombstoned while the lent restorable tab is spared.
        let out = close_tabs(&scoped, &json!({ "group": "g" })).await.unwrap();
        assert!(!out.is_error);
        assert_eq!(output_json(&out)["closed"], json!([1, 2, 3]));
        {
            let st = relay.st();
            for target in ["T1", "T2", "T3"] {
                assert!(st.tabs.is_tombstoned("b1", target), "{target} should be tombstoned");
            }
            assert!(st.tabs.is_away(4) && !st.tabs.is_tombstoned("b1", "T4"), "lent restorable tab must be spared");
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn close_tabs_rejects_overflowing_idle_minutes_without_mutating_tabs() {
        let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-close-overflow-{}", browse_core::rand::random_hex(6))));
        let relay = Relay::new(RelayConfig {
            paths: paths.clone(),
            configured_port: 0,
            port: 0,
            host: "127.0.0.1".into(),
            version: "0".into(),
            build_id: String::new(),
            auto_update: None,
            firefox: None,
            installed: None,
            profile_names: None,
        })
        .unwrap();
        assert!(relay.st().tabs.insert_restorable(PersistedTab {
            tab: 1,
            local_tab: Some(1),
            target_id: "T1".into(),
            browser_key: "b1".into(),
            opener: None,
            options: TabOptions { group: Some("g".into()), ..TabOptions::default() },
            created_at: String::new(),
            chosen: None,
            lent: false,
        }));
        let scoped = ScopedBrowser::new(relay.clone(), crate::relay::Caller::Shared);
        for huge in [json!(1e308), json!(1e20)] {
            let err = close_tabs(&scoped, &json!({ "group": "g", "idleMinutes": huge })).await.unwrap_err().to_string();
            assert!(err.contains("idleMinutes"), "{huge}: {err}");
            let st = relay.st();
            assert!(st.tabs.is_away(1) && !st.tabs.is_tombstoned("b1", "T1"));
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn handoff_timeout_and_deadline_do_not_overflow() {
        assert_eq!(handoff_timeout(&json!({ "timeoutSeconds": MAX_HANDOFF_TIMEOUT_SECS })).unwrap(), Duration::from_secs(MAX_HANDOFF_TIMEOUT_SECS));
        for huge in [MAX_HANDOFF_TIMEOUT_SECS + 1, u64::MAX / 1_000 + 1, u64::MAX] {
            let err = handoff_timeout(&json!({ "timeoutSeconds": huge })).unwrap_err().to_string();
            assert!(err.contains("timeoutSeconds"), "{huge}: {err}");
        }
        assert_eq!(crate::presentation::handoff_deadline_ms(1_000, Duration::from_secs(5)), 6_000);
        assert_eq!(crate::presentation::handoff_deadline_ms(u64::MAX - 10, Duration::from_secs(1)), u64::MAX);
        assert_eq!(crate::presentation::handoff_deadline_ms(1_000, Duration::MAX), u64::MAX);
    }
}
