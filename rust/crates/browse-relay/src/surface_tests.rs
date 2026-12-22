//! The tools and instructions each MCP client gets over HTTP.

use super::*;

/// The relay picks a client's tools and instructions by the name the MCP proxy forwards.
#[tokio::test]
async fn the_client_name_decides_tools_and_instructions() {
    if std::env::var_os("OPENCODE_BROWSER_TOOLS").is_some() {
        return;
    }
    let h = harness().await;
    let port = h.handle.port();
    let auth = format!("Bearer {}", h.handle.token());
    let ask = |path: &'static str, client: &'static str, requested: Option<&'static str>| {
        let auth = auth.clone();
        async move {
            let mut headers = vec![("Authorization", auth.as_str()), (browse_core::CLIENT_HEADER, client)];
            headers.extend(requested.map(|surface| (browse_core::TOOLS_HEADER, surface)));
            crate::client::request(port, "GET", path, &headers, None, Duration::from_secs(5)).await.unwrap().json().unwrap()
        }
    };
    let get = |path: &'static str, client: &'static str| ask(path, client, None);
    let names = |tools: Value| tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    // This registry has no execute tool; the execute surface keeps status and tabs.
    assert_eq!(names(get("/tools", "claude-code").await), ["status", "tabs"]);
    assert!(names(get("/tools", "opencode").await).contains(&"handoff".to_string()));
    let plain = get("/instructions", "opencode").await;
    let plain_text = plain["instructions"].as_str().unwrap();
    assert!(plain_text.contains("skill://browse/SKILL.md") && plain_text.contains("navigate"), "{plain}");
    assert!(plain_text.len() < 400, "instructions stay short: {}", plain_text.len());
    let scripted = get("/instructions", "cursor").await;
    let scripted_text = scripted["instructions"].as_str().unwrap();
    assert!(scripted_text.contains("skill://browse/SKILL.md") && scripted_text.contains("execute"), "{scripted}");
    assert!(scripted_text.len() < 450, "execute instructions stay short: {}", scripted_text.len());
    // Both surfaces share one rules file, so verification and auth guidance cannot drift apart.
    let plain_skill = get("/skill", "opencode").await;
    let plain_skill_text = plain_skill["skill"].as_str().unwrap();
    let scripted_skill = get("/skill", "cursor").await;
    let scripted_skill_text = scripted_skill["skill"].as_str().unwrap();
    assert!(scripted_skill_text.contains("browse.navigate({ url, browser })"), "{scripted_skill}");
    assert!(!scripted_skill_text.contains("page.goto(url, { browser })"), "{scripted_skill}");
    for body in [plain_skill_text, scripted_skill_text] {
        assert!(body.contains("## Page verification screens"), "{body}");
        assert!(body.contains("Didn't clear, a hold you can't finish, or a second check"), "{body}");
        assert!(body.contains("Complete logins and 2FA when you have credentials or codes"), "{body}");
    }
    // Logins and 2FA are handed off only without credentials/codes: an unconditional rule blocks authorized vaults (e.g. Deadbolt).
    for given in [plain_text, scripted_text] {
        assert!(given.to_ascii_lowercase().contains("complete logins and 2fa yourself when you have credentials or codes"), "{given}");
        assert!(given.contains("close tabs you opened when done"), "{given}");
    }
    // A client that asks for its tools (`browse mcp --tools`) gets them whatever its name.
    assert!(names(ask("/tools", "codex", Some("plain")).await).contains(&"handoff".to_string()));
    assert_eq!(names(ask("/tools", "opencode", Some("execute")).await), ["status", "tabs"]);
    let asked = ask("/instructions", "codex", Some("plain")).await;
    assert!(asked["instructions"].as_str().unwrap().contains("navigate"), "{asked}");
}

/// Wrong types fail before a tool runs, in OpenCode's shape; arguments a tool doesn't take are named only when the
/// call fails anyway, and never fail a call that works.
#[tokio::test]
async fn wrong_argument_types_and_ignored_arguments_are_explained() {
    let (h, _seen, _events) = connected("profile-validate", 190).await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let call = |name: &str, arguments: Value| json!({ "name": name, "arguments": arguments });
    let error = |output: &Value| output["content"][0]["text"].as_str().unwrap_or_default().to_string();

    let (_, typed) = http(port, "POST", "/tools/call", Some(&token), Some(call("tabs", json!({ "action": "close", "idleMinutes": "ten", "foo": 1 })))).await;
    assert_eq!(typed["isError"], true);
    let text = error(&typed);
    assert!(text.starts_with("Invalid arguments for tool \"tabs\":\n- idleMinutes: expected number, got \"ten\""), "{text}");
    assert!(text.contains("Ignored: foo (not tabs arguments). tabs takes: "), "{text}");
    assert!(text.contains("Arguments provided:") && text.ends_with("Update the arguments and call the tool again."), "{text}");

    let (_, failed) = http(port, "POST", "/tools/call", Some(&token), Some(call("tabs", json!({ "action": "close", "text": "x" })))).await;
    assert_eq!(failed["isError"], true);
    assert!(error(&failed).contains("\nIgnored: text (not tabs arguments). tabs takes: "), "{}", error(&failed));

    let (_, works) = http(port, "POST", "/tools/call", Some(&token), Some(call("tabs", json!({ "action": "list", "text": "x" })))).await;
    assert_ne!(works["isError"], true, "an extra argument never fails a call: {works}");
    assert!(!works.to_string().contains("Ignored"), "{works}");
}

#[tokio::test]
async fn click_hints_only_list_enabled_labs() {
    let (h, _seen, events) = connected("profile-click-labs", 191).await;
    let relay = h.handle.relay.clone();
    relay.tools.write().unwrap().extend(browse_page::tools());
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;

    for (args, feature) in [
        (json!({ "tab": tab, "x": 5, "y": 5, "hold": 500 }), "Press and hold is a browse Labs feature"),
        (json!({ "tab": tab, "selector": "button", "frame": "iframe" }), "Iframe option for input tools"),
    ] {
        let output = tool(&relay, "click", args).await;
        let text = tool_text(&output);
        assert!(output.is_error && text.contains(feature) && !text.contains("Ignored:"), "{text}");
    }

    let typo = || tool(&relay, "click", json!({ "tab": tab, "ref": 5, "bogus": true }));
    let off = tool_text(&typo().await);
    assert!(off.contains("Ignored: bogus (not click arguments). click takes: "), "{off}");
    assert!(!off.contains("hold") && !off.contains("frame"), "{off}");

    events.send(json!({ "method": "settings", "params": { "humanInput": "on", "labs": { "hold": "on", "inputFrame": "on" }, "idleMinutes": 10 } })).unwrap();
    eventually("both click labs", || relay.lab_on_anywhere("hold") && relay.lab_on_anywhere("inputFrame")).await;
    let on = tool_text(&typo().await);
    assert!(on.contains("hold") && on.contains("frame"), "{on}");
}
