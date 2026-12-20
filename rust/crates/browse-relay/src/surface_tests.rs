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
    assert!(plain["instructions"].as_str().unwrap().contains("Pass that `tab` to every other tool"), "{plain}");
    let scripted = get("/instructions", "cursor").await;
    assert!(scripted["instructions"].as_str().unwrap().contains("execute"), "{scripted}");
    let plain_skill = get("/skill", "opencode").await;
    assert!(plain_skill["skill"].as_str().unwrap().contains("## Page verification screens"), "{plain_skill}");
    let scripted_skill = get("/skill", "cursor").await;
    assert!(scripted_skill["skill"].as_str().unwrap().contains("execute"), "{scripted_skill}");
    // Logins and 2FA are handed off only without credentials/codes: an unconditional rule blocks authorized vaults (e.g. Deadbolt).
    for given in [&plain, &scripted] {
        assert!(given["instructions"].as_str().unwrap().contains("Complete logins and 2FA yourself when you have the credentials or codes"), "{given}");
    }
    // A client that asks for its tools (`browse mcp --tools`) gets them whatever its name.
    assert!(names(ask("/tools", "codex", Some("plain")).await).contains(&"handoff".to_string()));
    assert_eq!(names(ask("/tools", "opencode", Some("execute")).await), ["status", "tabs"]);
    let asked = ask("/instructions", "codex", Some("plain")).await;
    assert!(asked["instructions"].as_str().unwrap().contains("Pass that `tab` to every other tool"), "{asked}");
}
