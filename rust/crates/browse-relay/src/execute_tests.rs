//! `execute` scripts through the relay: the tabs a script works in count as the execute call's, so they stay busy
//! and focused for the whole script, idle waits included, and the input it sends after a wait isn't throttled.

use super::*;

#[path = "chromium_live_tests.rs"]
mod chromium_live_tests;

/// A relay with the page tools and `execute` registered the way the browse binary does.
async fn execute_harness() -> Harness {
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-test-{}", browse_core::rand::random_hex(6))));
    let options = ServeOptions { port: Some(0), paths: paths.clone(), version: "0.0.0-test".into(), ..ServeOptions::default() };
    let mut tools = crate::tools();
    tools.extend(browse_page::tools());
    let execute = browse_script::tools(&tools);
    tools.extend(execute);
    Harness { handle: start(options, tools).await.unwrap(), paths }
}

/// [execute_harness] with a connected fake extension.
pub(super) async fn connected_with_execute(profile: &str, next_tab: i64) -> (Harness, Arc<Seen>, mpsc::UnboundedSender<Value>) {
    let h = execute_harness().await;
    let socket = pair_with_token(h.handle.port(), &h.paths, profile).await;
    let (seen, events) = fake_extension(socket, next_tab);
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = h.handle.relay.clone();
    eventually("the browser to connect", || relay.st().connected()).await;
    (h, seen, events)
}

/// The CDP commands sent to `tab`: before `from`, and from `from` on.
fn commands_split(seen: &Seen, tab: i64, from: usize) -> (Vec<Value>, Vec<Value>) {
    let all: Vec<Value> = seen.0.lock().unwrap().clone();
    let (before, after) = all.split_at(from);
    let to_tab = |c: &&Value| c["method"] == "debugger.sendCommand" && c["params"]["tabId"] == tab;
    (before.iter().filter(to_tab).cloned().collect(), after.iter().filter(to_tab).cloned().collect())
}

fn focus_value(command: &Value) -> Option<bool> {
    (command["params"]["method"] == "Emulation.setFocusEmulationEnabled").then(|| command["params"]["params"]["enabled"] == json!(true))
}

/// Checks that the script's input went out only with focus emulation on (as left by the commands `before` it, or
/// turned on while it ran) and that nothing turned it off while the script ran.
fn assert_focused_input(seen: &Seen, tab: i64, from: usize) {
    let (before, commands) = commands_split(seen, tab, from);
    let mut focused = before.iter().rev().find_map(focus_value).unwrap_or(false);
    let (mut clicks, mut keys) = (0, 0);
    for command in &commands {
        let method = command["params"]["method"].as_str().unwrap_or("");
        match method {
            "Emulation.setFocusEmulationEnabled" => {
                let enabled = focus_value(command) == Some(true);
                assert!(enabled || !focused, "focus emulation went off while the script ran: {commands:#?}");
                focused = enabled;
            }
            "Input.dispatchMouseEvent" | "Input.dispatchKeyEvent" => {
                assert!(focused, "{method} went out without focus emulation: {commands:#?}");
                if method == "Input.dispatchMouseEvent" && command["params"]["params"]["type"] == "mousePressed" {
                    clicks += 1;
                }
                if method == "Input.dispatchKeyEvent" && command["params"]["params"]["type"] == "keyDown" {
                    keys += 1;
                }
            }
            _ => {}
        }
    }
    assert!(clicks >= 1 && keys >= 1, "the script clicked and pressed a key: {commands:#?}");
}

async fn execute(relay: &Arc<crate::relay::Relay>, arguments: Value) {
    let output = tool(relay, "execute", arguments).await;
    assert!(!output.is_error, "{}", tool_text(&output));
}

/// Clicks, waits past the idle delay (1.5 s), then clicks and presses a key.
const CLICK_WAIT_CLICK: &str = "await page.mouse.click(5, 5); await page.waitForTimeout(2000); await page.mouse.click(5, 5); await page.keyboard.press(\"a\"); return \"done\"";

/// #693: a script that opens its own tab and waits keeps the tab focused for the input it sends after the wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_input_after_a_wait_in_the_scripts_own_tab_stays_focused() {
    let (h, seen, _events) = connected_with_execute("profile-execute-own", 930).await;
    let relay = h.handle.relay.clone();
    let code = format!("page = await context.newPage({{}}); {CLICK_WAIT_CLICK}");
    execute(&relay, json!({ "code": code })).await;
    assert_focused_input(&seen, 930, 0);
    eventually_within("the tab to go idle", Duration::from_secs(5), || {
        !relay.st().tab_busy(930)
            && seen
                .commands("pageStatus.set")
                .iter()
                .rev()
                .find(|c| c["params"]["tabId"] == 930)
                .is_some_and(|c| c["params"]["status"]["state"] == "attached")
    })
    .await;
    assert!(relay.st().tabs[&930].is_focused(), "agent-owned tab holds focus emulation across short pauses");
    relay.release_focus(930, false);
    assert!(!relay.st().tabs[&930].is_focused());
}

/// #693: `execute` with `tab` on a tab another call just used, and on one idle for longer than the idle delay, keeps
/// it busy and focused for its input, so an idle timer from the earlier call can't turn focus off mid-script.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_input_after_a_wait_in_an_open_tab_stays_focused() {
    let (h, seen, _events) = connected_with_execute("profile-execute-open", 940).await;
    let relay = h.handle.relay.clone();
    for (tab, idle) in [(940, Duration::ZERO), (941, Duration::from_millis(2200))] {
        let opened = tool(&relay, "tabs", json!({ "action": "new" })).await;
        assert_eq!(text(&serde_json::to_value(&opened).unwrap())["tab"], tab);
        let before_eval = seen.cdp("Emulation.setFocusEmulationEnabled").len();
        tool(&relay, "eval", json!({ "tab": tab, "expression": "1" })).await;
        assert_eq!(seen.cdp("Emulation.setFocusEmulationEnabled").len(), before_eval, "eval must not toggle focus emulation");
        tokio::time::sleep(idle).await;
        let from = seen.0.lock().unwrap().len();
        let code = "await page.waitForTimeout(2000); await page.mouse.click(5, 5); await page.keyboard.press(\"a\"); return \"done\"";
        execute(&relay, json!({ "code": code, "tab": tab })).await;
        assert_focused_input(&seen, tab, from);
    }
}
