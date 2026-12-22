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
