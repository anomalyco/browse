//! What an MCP client sees, decided here so the MCP proxy only forwards the client's name (CLIENT_HEADER): OpenCode
//! composes plain tools in its own code mode; other clients get `execute` plus `status` and `tabs`.
//! A client can ask for a surface itself (`browse mcp --tools`, sent as TOOLS_HEADER), and
//! OPENCODE_BROWSER_TOOLS=plain|execute|all on the relay overrides both. A caller that names no client (the CLI) gets
//! every tool.

use browse_core::ToolSpec;

/// Short, always-in-context MCP instructions for clients without the Skills extension: points at
/// `skill://browse/SKILL.md` (also served via `resources/read`) and keeps the minimum safety floor for clients that
/// don't read MCP resources.
const INSTRUCTIONS: &str = "browse drives the user's real browser. Read `skill://browse/SKILL.md` before acting. Open a tab with `navigate` (pass its `tab` to later calls), inspect with `snapshot`, try a visible page check once before `handoff`, complete logins and 2FA yourself when you have credentials or codes, and close tabs you opened when done.";
const EXECUTE_INSTRUCTIONS: &str = "browse drives the user's real browser via `execute` (`page`, `snapshot()`, `ref()`, `handoff()`, `state`, `browse.<tool>()`). Read `skill://browse/SKILL.md` before calling it. Pass the returned `tab` between calls, try a visible page check once before `handoff()`, complete logins and 2FA yourself when you have credentials or codes, and close tabs you opened when done.";
macro_rules! skill_text {
    ($file:literal $(, $extra:expr)*) => {
        concat!(include_str!($file), "\n", include_str!("skill-rules.md") $(, $extra)*)
    };
}
/// One OpenCode MCP server serves every kind of session, with or without an in-app browser.
macro_rules! in_app_rule {
    () => {
        concat!(r#"- **In-app browser (OpenCode Desktop).** Omit `browser` by default; in Desktop sessions, `file:` and `artifact:` URLs open in the session's `in-app` pane automatically, and pass `browser: "in-app"` for a preview beside the chat or a remote server's `localhost`. In-app tabs are private to the session and have no external-browser logins; if unavailable (e.g., TUI/CLI), omit `browser`."#, "\n")
    };
}
const SKILL: &str = skill_text!("skill-plain.md");
const EXECUTE_SKILL: &str = skill_text!("skill-execute.md");
const OPENCODE_SKILL: &str = skill_text!("skill-plain.md", in_app_rule!());
const OPENCODE_EXECUTE_SKILL: &str = skill_text!("skill-execute.md", in_app_rule!());
const EXECUTE: &str = "execute";
/// What clients without a code mode see: `execute` for the browser work, and the tools to look around and clean up.
const EXECUTE_SURFACE: &[&str] = &[EXECUTE, "status", "tabs"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Surface {
    Plain,
    Execute,
    All,
}

impl Surface {
    /// `plain`, `execute` or `all` (any case); None for anything else.
    pub fn parse(name: &str) -> Option<Surface> {
        match name.trim().to_ascii_lowercase().as_str() {
            "plain" => Some(Surface::Plain),
            "execute" => Some(Surface::Execute),
            "all" => Some(Surface::All),
            _ => None,
        }
    }
}

/// The surface for a client by its `clientInfo.name` and the surface it asked for (`requested`, from
/// `browse mcp --tools`), honoring OPENCODE_BROWSER_TOOLS.
pub fn for_client(client: &str, requested: Option<&str>) -> Surface {
    choose(std::env::var("OPENCODE_BROWSER_TOOLS").ok().as_deref(), requested, client)
}

/// OPENCODE_BROWSER_TOOLS first, then what the client asked for, then its name. A value that isn't a surface counts as
/// unset.
fn choose(global: Option<&str>, requested: Option<&str>, client: &str) -> Surface {
    if let Some(surface) = global.and_then(Surface::parse).or_else(|| requested.and_then(Surface::parse)) {
        return surface;
    }
    if is_opencode(client) { Surface::Plain } else { Surface::Execute }
}

/// OpenCode sends clientInfo { name: "opencode" }, and its desktop app "opencode-desktop".
pub fn is_opencode(client: &str) -> bool {
    let name = client.trim().to_ascii_lowercase();
    name == "opencode" || name.starts_with("opencode-")
}

/// The tools a client sees; `client` None (the CLI, a health check) sees them all.
pub fn tools(client: Option<&str>, requested: Option<&str>, specs: Vec<ToolSpec>) -> Vec<ToolSpec> {
    match client.map(|client| for_client(client, requested)).unwrap_or(Surface::All) {
        Surface::All => specs,
        Surface::Plain => specs.into_iter().filter(|s| s.name != EXECUTE).collect(),
        Surface::Execute => EXECUTE_SURFACE.iter().filter_map(|name| specs.iter().find(|s| s.name == *name).cloned()).collect(),
    }
}

/// Leaves out the tools, and tool arguments, of Labs features that are off (`on` says which are on).
pub fn labs(specs: Vec<ToolSpec>, on: impl Fn(&str) -> bool) -> Vec<ToolSpec> {
    specs
        .into_iter()
        .filter(|spec| crate::settings::LAB_TOOLS.iter().all(|&(tool, lab)| spec.name != tool || on(lab)))
        .map(|mut spec| {
            for (tool, arg, lab) in crate::settings::LAB_ARGS {
                if spec.name == tool && !on(lab)
                    && let Some(props) = spec.input_schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
                        props.remove(arg);
                    }
            }
            for (tool, action, lab) in crate::settings::LAB_ACTIONS {
                if spec.name == tool && !on(lab) {
                    without_action(&mut spec, action);
                }
            }
            spec
        })
        .collect()
}

/// Takes a Labs action out of a tool's `action` enum, and the description paragraph that starts with it.
fn without_action(spec: &mut ToolSpec, action: &str) {
    if let Some(values) = spec.input_schema.pointer_mut("/properties/action/enum").and_then(|v| v.as_array_mut()) {
        values.retain(|v| v != action);
    }
    let lead = format!("`{action}`");
    spec.description = spec.description.split("\n\n").filter(|p| !p.starts_with(&lead)).collect::<Vec<_>>().join("\n\n");
}

/// The MCP server instructions for a client.
pub fn instructions(client: &str, requested: Option<&str>) -> &'static str {
    match for_client(client, requested) {
        Surface::Plain => INSTRUCTIONS,
        Surface::Execute | Surface::All => EXECUTE_INSTRUCTIONS,
    }
}

/// The MCP skill body for a client (the proxy adds frontmatter).
pub fn skill(client: &str, requested: Option<&str>) -> &'static str {
    match (for_client(client, requested), is_opencode(client)) {
        (Surface::Plain, false) => SKILL,
        (Surface::Plain, true) => OPENCODE_SKILL,
        (Surface::Execute | Surface::All, false) => EXECUTE_SKILL,
        (Surface::Execute | Surface::All, true) => OPENCODE_EXECUTE_SKILL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec { name: name.into(), description: String::new(), input_schema: json!({}), output_schema: None }
    }

    #[test]
    fn labs_tools_are_listed_only_when_on() {
        let all = || ["navigate", "pdf", "hold"].map(spec).to_vec();
        let names = |list: Vec<ToolSpec>| list.into_iter().map(|s| s.name).collect::<Vec<_>>();
        assert_eq!(names(labs(all(), |_| false)), ["navigate", "hold"]);
        assert_eq!(names(labs(all(), |lab| lab == "pdf")), ["navigate", "pdf", "hold"]);
    }

    #[test]
    fn labs_actions_are_listed_only_when_on() {
        let tabs = || {
            let schema = json!({ "type": "object", "properties": { "action": { "type": "string", "enum": ["list", "new", "close", "restrict"] } } });
            vec![ToolSpec { name: "tabs".into(), description: "List tabs.\n\n`restrict` narrows one.".into(), input_schema: schema, output_schema: None }]
        };
        let off = labs(tabs(), |_| false);
        assert_eq!(off[0].input_schema["properties"]["action"]["enum"], json!(["list", "new", "close"]));
        assert_eq!(off[0].description, "List tabs.");
        let on = labs(tabs(), |lab| lab == "restrictTabs");
        assert_eq!(on[0].input_schema["properties"]["action"]["enum"], json!(["list", "new", "close", "restrict"]));
        assert_eq!(on[0].description, "List tabs.\n\n`restrict` narrows one.");
    }

    #[test]
    fn labs_arguments_are_listed_only_when_on() {
        let click = || {
            let schema = json!({ "type": "object", "properties": { "ref": { "type": "string" }, "hold": { "type": "integer" } } });
            vec![ToolSpec { name: "click".into(), description: String::new(), input_schema: schema, output_schema: None }]
        };
        let props = |list: Vec<ToolSpec>| list[0].input_schema["properties"].as_object().unwrap().keys().cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        assert_eq!(props(labs(click(), |_| false)), ["ref"]);
        assert_eq!(props(labs(click(), |lab| lab == "hold")), ["hold", "ref"]);
    }

    #[test]
    fn opencode_gets_plain_tools_and_others_execute() {
        assert_eq!(choose(None, None, "opencode"), Surface::Plain);
        assert_eq!(choose(None, None, "OpenCode-desktop"), Surface::Plain);
        assert_eq!(choose(None, None, "claude-code"), Surface::Execute);
        assert_eq!(choose(None, None, ""), Surface::Execute);
        assert_eq!(choose(Some("all"), None, "opencode"), Surface::All);
        assert_eq!(choose(Some("EXECUTE"), None, "opencode"), Surface::Execute);
        let all = || ["status", "tabs", "navigate", "click", "execute", "settings"].map(spec).to_vec();
        let names = |list: Vec<ToolSpec>| list.into_iter().map(|s| s.name).collect::<Vec<_>>();
        if std::env::var_os("OPENCODE_BROWSER_TOOLS").is_none() {
            assert_eq!(names(tools(Some("opencode"), None, all())), ["status", "tabs", "navigate", "click", "settings"]);
            assert_eq!(names(tools(Some("claude-code"), None, all())), ["execute", "status", "tabs"]);
            assert_eq!(names(tools(Some("codex"), Some("plain"), all())), ["status", "tabs", "navigate", "click", "settings"]);
            assert!(instructions("opencode", None).contains("navigate"));
            assert!(instructions("cursor", None).contains("execute"));
            assert!(instructions("cursor", Some("plain")).contains("navigate"));
            assert!(skill("opencode", None).contains("## Page verification screens"));
            assert!(skill("cursor", None).contains("execute"));
            assert!(skill("cursor", Some("plain")).contains("## Page verification screens"));
        }
        assert_eq!(names(tools(None, None, all())).len(), 6, "the CLI sees every tool");
    }

    #[test]
    fn only_opencode_hears_of_the_in_app_browser() {
        assert!(is_opencode(" OpenCode ") && is_opencode("opencode-desktop"));
        assert!(["", "my-opencode", "opencode2", "not opencode"].iter().all(|name| !is_opencode(name)));
        if std::env::var_os("OPENCODE_BROWSER_TOOLS").is_none() {
            for (surface, base) in [("plain", SKILL), ("execute", EXECUTE_SKILL)] {
                assert!(skill("opencode", Some(surface)).strip_prefix(base).is_some_and(|rule| rule.starts_with("- **In-app browser")));
                assert_eq!(skill("codex", Some(surface)), base);
            }
        }
    }

    #[test]
    fn a_client_can_ask_for_its_surface_and_the_relay_setting_wins() {
        assert_eq!(choose(None, Some("plain"), "codex"), Surface::Plain);
        assert_eq!(choose(None, Some("Execute"), "opencode"), Surface::Execute);
        assert_eq!(choose(None, Some("all"), "codex"), Surface::All);
        assert_eq!(choose(Some("execute"), Some("plain"), "codex"), Surface::Execute, "OPENCODE_BROWSER_TOOLS wins");
        assert_eq!(choose(None, Some("bogus"), "opencode"), Surface::Plain, "an unknown value falls back to the name");
        assert_eq!(choose(Some("bogus"), Some("plain"), "claude-code"), Surface::Plain);
    }
}
