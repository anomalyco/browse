//! Talking to the local relay, and starting it when nothing is listening (cli/src/relay/lifecycle.ts).

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use browse_core::{ToolCallRequest, ToolOutput, ToolSpec};
use serde_json::Value;

use crate::http;
use crate::relay_api;

pub enum Probe {
    Running(Value),
    Absent,
    /// Something answered that isn't a browse relay.
    Foreign(String),
}

/// What one `/version` answer means.
pub(crate) enum Answer {
    Browse(Value),
    Starting,
    Other,
}

fn answer(status: u16, body: &[u8]) -> Answer {
    match serde_json::from_slice::<Value>(body) {
        Ok(version) if status == 200 && browse_relay::protocol::is_browse_version(&version) => Answer::Browse(version),
        // A browse relay still starting answers 503 with this code; any other 503 is another program holding the port.
        Ok(version) if status == 503 && version["code"].as_str() == Some("relay-starting") => Answer::Starting,
        _ => Answer::Other,
    }
}

/// One open `/version` answer at `endpoint`, with transport errors left for the caller to judge. A stop keeps this
/// apart from a complete reply: a relay that reset or stalled may still be shutting down, unlike one that answered.
pub(crate) fn answer_at(endpoint: &str, timeout: Duration) -> Result<Answer, http::Error> {
    let response = http::request(endpoint, "GET", "/version", &[], None, Some(timeout))?;
    Ok(answer(response.status, &response.body))
}

/// One endpoint and what answers its open `/version` there. A stop keeps both, so its token and its wait stay on
/// the relay it verified.
pub(crate) fn probe_endpoint() -> (String, Probe) {
    let endpoint = relay_api::endpoint();
    let probe = match probe_at(&endpoint) {
        // Another OS user's relay on the default port answers /version like ours but turns this install's token away:
        // it can't serve us, so it counts as another program's and an unpinned relay starts on a fallback port.
        Probe::Running(version) if !crate::legacy::is_legacy(&version) && !recorded(&version) && refuses_token(&endpoint) => Probe::Foreign(format!(
            "port {} is in use by another user's browse relay, so this one can't use it. Pick another port for browse with OPENCODE_BROWSER_PORT (set it where your agent starts, then restart the agent)",
            endpoint.rsplit(':').next().unwrap_or("")
        )),
        probe => probe,
    };
    (endpoint, probe)
}

/// Whether `version` is the relay this install's relay.json records: it is ours without asking.
fn recorded(version: &Value) -> bool {
    browse_relay::port::read_relay_state(&relay_api::paths(), browse_relay::port::configured_port()).is_some_and(|state| version["instanceId"] == state.instance_id.as_str())
}

/// Whether the relay at `endpoint` turns this install's token away (browse_relay::port::refuses_token).
fn refuses_token(endpoint: &str) -> bool {
    let Some(token) = relay_api::token() else { return false };
    let auth = format!("Bearer {token}");
    matches!(http::request(endpoint, "GET", "/instructions", &[("Authorization", auth.as_str())], None, Some(Duration::from_secs(5))), Ok(response) if browse_relay::port::refuses(response.status, &response.body))
}

pub fn probe() -> Probe {
    probe_endpoint().1
}

/// What answers a relay's open `/version` at `endpoint`. A handover passes the endpoint `/shutdown` went to: resolving
/// it again after the old relay deletes relay.json falls back to the default port, where another program may answer.
pub fn probe_at(endpoint: &str) -> Probe {
    match answer_at(endpoint, Duration::from_secs(5)) {
        Err(http::Error::Unreachable(_)) => Probe::Absent,
        Err(error) => Probe::Foreign(format!("{endpoint} didn't answer /version: {error}")),
        Ok(Answer::Browse(version)) => Probe::Running(version),
        Ok(Answer::Starting) => Probe::Absent,
        Ok(Answer::Other) => Probe::Foreign(format!(
            "port {} is in use by another program, so the browse relay can't start there. Stop that program, or pick another port for browse with OPENCODE_BROWSER_PORT (set it where your agent starts, then restart the agent)",
            endpoint.rsplit(':').next().unwrap_or("")
        )),
    }
}

/// Why no relay can start, when another program holds a pinned port: `ensure` fails with this message, and an
/// unpinned relay would take a fallback port instead.
pub fn blocked(probe: &Probe) -> Option<&str> {
    match probe {
        Probe::Foreign(message) if browse_relay::port::pinned() => Some(message),
        _ => None,
    }
}

/// The running relay's /version, starting one when none is listening.
pub fn ensure() -> anyhow::Result<Value> {
    let (endpoint, found) = probe_endpoint();
    match found {
        // A relay of the TypeScript browse can't serve this build: hand over to this one.
        Probe::Running(version) if crate::legacy::is_legacy(&version) => crate::legacy::stop(&endpoint, &version, false)?,
        Probe::Running(version) => return Ok(version),
        // Another program's server on the default port: a relay that may choose its port takes a free fallback one.
        Probe::Foreign(message) if browse_relay::port::pinned() => bail!(message),
        Probe::Foreign(_) | Probe::Absent => {}
    }
    if matches!(std::env::var("OPENCODE_BROWSER_AUTOSTART").as_deref(), Ok("0" | "false")) {
        bail!("automatic relay startup is disabled; no relay is running at {}", relay_api::endpoint());
    }
    start()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match probe() {
            Probe::Running(version) => return Ok(version),
            Probe::Foreign(message) if Instant::now() > deadline => bail!(message),
            _ if Instant::now() > deadline => bail!("browse relay did not start at {}", relay_api::endpoint()),
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// The relay pid from its `/version`, when it is safe to signal: a positive `i32` and not this process. Parsing
/// through `i32` first keeps a bogus huge pid from wrapping into a negative kill target.
pub(crate) fn stop_pid(version: &Value) -> Option<u32> {
    let pid = version.get("pid").and_then(Value::as_u64).and_then(|pid| i32::try_from(pid).ok()).filter(|pid| *pid > 0)?;
    let pid = u32::try_from(pid).ok()?;
    (pid != std::process::id()).then_some(pid)
}

/// Stops a running relay and waits until it's done: the tab registry and shutdown log are written before relay.json
/// goes. Agent tabs stay open and the next relay takes them back.
pub fn stop() -> anyhow::Result<bool> {
    let (endpoint, found) = probe_endpoint();
    let version = match found {
        Probe::Running(version) => version,
        _ => return Ok(false),
    };
    if crate::legacy::is_legacy(&version) {
        crate::legacy::stop(&endpoint, &version, true)?;
        return Ok(true);
    }
    let instance = version.get("instanceId").and_then(Value::as_str).unwrap_or_default().to_owned();
    let pid = stop_pid(&version);
    let paths = relay_api::paths();
    let configured = browse_relay::port::configured_port();
    // The relay removes relay.json after its final tab write and shutdown log (serve.rs). While it still names this
    // instance, the files it writes as it exits may still come, so uninstall can't delete browse's folders yet.
    let recorded = browse_relay::port::read_relay_state(&paths, configured).is_some_and(|state| state.instance_id == instance);
    let auth = format!("Bearer {}", relay_api::token().unwrap_or_default());
    match http::request(&endpoint, "POST", "/shutdown", &[("Authorization", auth.as_str())], Some(b"{}"), Some(Duration::from_secs(10))) {
        Ok(response) if (200..300).contains(&response.status) => {}
        // It stopped before answering: wait for it to finish with its files below.
        Err(http::Error::Unreachable(_)) => {}
        Ok(response) => bail!("the browse relay didn't stop: {}", String::from_utf8_lossy(&response.body).trim()),
        Err(error) => bail!("the browse relay didn't stop: {error}"),
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let answering = matches!(probe_at(&endpoint), Probe::Running(v) if v.get("instanceId").and_then(Value::as_str) == Some(instance.as_str()));
        // relay.json is the relay's last write (serve.rs), so while it still names this instance the relay may still be
        // writing the tab registry and shutdown log. Without one, only its process going tells us it's done. A pid
        // reused by another process can hold the wait up, but only until the deadline below.
        let writing = recorded && browse_relay::port::read_relay_state(&paths, configured).is_some_and(|state| state.instance_id == instance);
        let alive = pid.is_some_and(browse_core::sys::process_alive);
        let waiting = if recorded { writing && (pid.is_none() || alive) } else { alive };
        if !answering && !waiting {
            return Ok(true);
        }
        if Instant::now() > deadline {
            bail!("the browse relay accepted the shutdown but is still running");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Restarts a running relay so it picks up changed settings (where it listens). Returns false when it couldn't.
pub fn restart() -> anyhow::Result<bool> {
    match stop() {
        Ok(true) => ensure().map(|_| true),
        Ok(false) => Ok(true),
        Err(_) => Ok(false),
    }
}

/// This executable's path, even after an update replaced the file it was started from.
pub fn current_exe() -> anyhow::Result<std::path::PathBuf> {
    let exe = std::env::current_exe().context("can't locate the browse executable")?;
    let text = exe.to_string_lossy();
    Ok(text.strip_suffix(" (deleted)").map(Into::into).unwrap_or(exe))
}

const ENV_NAMES: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "TEMP", "TMP", "LANG", "LANGUAGE", "TZ", "XDG_DATA_HOME",
    "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "XDG_BIN_HOME", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS",
    "DISPLAY", "WAYLAND_DISPLAY",
    "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "ALL_PROXY", "SSL_CERT_FILE", "SSL_CERT_DIR", "SYSTEMROOT", "SYSTEMDRIVE",
    "WINDIR", "COMSPEC", "PATHEXT", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "PROGRAMFILES",
    "PROGRAMFILES(X86)", "HOMEDRIVE", "HOMEPATH", "USERNAME",
];

/// Starts `browse serve` detached from this install's executable: for a global install, the binary the launcher runs
/// now, which an update may have moved to another platform package.
pub fn start() -> anyhow::Result<()> {
    match crate::update::install().executable() {
        Some(executable) => start_from(&executable),
        None => start_from(&current_exe()?),
    }
}

/// Starts `<executable> serve` detached, with only the environment it needs (never the agent's API keys).
pub fn start_from(executable: &std::path::Path) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(systemd_run) = systemd_run()
        && let Some(child) = start_in_scope(&systemd_run, executable)
    {
        reap(child);
        return Ok(());
    }
    let mut command = relay_command(executable);
    command.arg("serve");
    detach(&mut command);
    let child = spawn(&mut command).context("failed to start the browse relay")?;
    reap(child);
    Ok(())
}

/// Reaps a detached relay child when it eventually exits, so a long-lived caller (`browse mcp`) doesn't leave a
/// zombie process that `kill(pid, 0)` would still count as alive.
fn reap(mut child: std::process::Child) {
    let _ = std::thread::Builder::new().name("relay-reap".into()).spawn(move || {
        let _ = child.wait();
    });
}

/// `program` with stdio closed and the relay's environment: the allowlist, `OPENCODE_BROWSER_*`, locale and the package
/// managers' settings.
fn relay_command(program: &std::path::Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    for (name, value) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_uppercase();
        // The package managers' own settings, for a global install's updates.
        let npm = ["NPM_CONFIG_", "BUN_", "PNPM_", "YARN_", "VOLTA_", "COREPACK_"].iter().any(|p| upper.starts_with(p)) || upper == "NODE_EXTRA_CA_CERTS";
        if ENV_NAMES.contains(&upper.as_str()) || upper.starts_with("OPENCODE_BROWSER_") || upper.starts_with("LC_") || npm {
            command.env(name, value);
        }
    }
    // Started by browse, not a person in a terminal: it may restart itself onto an update (serve.rs).
    command.env("OPENCODE_BROWSER_MANAGED_RELAY", "1");
    command
}

/// `systemd-run` when this is a systemd machine. A process group doesn't leave the caller's cgroup, so when systemd
/// stops the scope an agent runs in (desktop apps start each agent session in its own), the relay would go with it.
#[cfg(target_os = "linux")]
fn systemd_run() -> Option<std::path::PathBuf> {
    if !std::path::Path::new("/run/systemd/system").is_dir() {
        return None;
    }
    browse_core::sys::on_path("systemd-run")
}

/// Starts the relay in a transient scope of its own under the user's systemd, so it outlives the caller's scope.
/// `systemd-run --scope` creates the scope and then execs the relay in place; None when it exited (or hung) before
/// that, e.g. with no user systemd or session bus, and the caller then starts the relay directly.
#[cfg(target_os = "linux")]
fn start_in_scope(systemd_run: &std::path::Path, executable: &std::path::Path) -> Option<std::process::Child> {
    let mut command = relay_command(systemd_run);
    command.args(["--user", "--scope", "--collect", "--quiet", "--description=browse relay", "--"]).arg(executable).arg("serve");
    detach(&mut command);
    scoped(command, executable, Duration::from_secs(3))
}

/// Spawns a launcher command that must `exec` into `target` within `timeout`. Matches `/proc/<pid>/exe` positively by
/// `(dev, ino)` against `target` so a script wrapper (whose exe is `/bin/sh`, not the launcher) never counts as
/// started before it actually execs the relay.
#[cfg(target_os = "linux")]
fn scoped(mut command: Command, target: &std::path::Path, timeout: Duration) -> Option<std::process::Child> {
    use std::os::unix::fs::MetadataExt;
    let wanted = std::fs::metadata(target).ok()?;
    let is_target = |meta: std::fs::Metadata| meta.dev() == wanted.dev() && meta.ino() == wanted.ino();
    let mut child = command.spawn().ok()?;
    let exe = format!("/proc/{}/exe", child.id());
    let deadline = Instant::now() + timeout;
    loop {
        if std::fs::metadata(&exe).is_ok_and(is_target) {
            return Some(child);
        }
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[cfg(unix)]
fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // Its own process group, so a terminal's Ctrl+C or an agent's exit doesn't take the relay with it. On Linux,
    // start_in_scope also takes it out of the caller's systemd scope.
    command.process_group(0);
}

#[cfg(unix)]
fn spawn(command: &mut Command) -> std::io::Result<std::process::Child> {
    command.spawn()
}

#[cfg(windows)]
fn detach(command: &mut Command) {
    detach_flags(command, true);
}

/// Leave the caller's job when it allows it, otherwise stay inside it: a job that forbids breakaway refuses the spawn
/// with ERROR_ACCESS_DENIED, and a relay that outlives its caller only until that caller's job ends beats no relay.
/// Retries on any error, like cli/src/relay/windows-launch.ts; the retry's error is the one reported.
#[cfg(windows)]
fn spawn(command: &mut Command) -> std::io::Result<std::process::Child> {
    match command.spawn() {
        Ok(child) => Ok(child),
        Err(_) => {
            detach_flags(command, false);
            command.spawn()
        }
    }
}

/// Win32 creation flags for the detached background relay.
///
/// Uses `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` (+ optional `CREATE_BREAKAWAY_FROM_JOB`) and deliberately omits
/// `DETACHED_PROCESS`. Per Microsoft's `CreateProcess` documentation, `CREATE_NO_WINDOW` is ignored when combined with
/// `DETACHED_PROCESS`, leaving the relay without any console so its console children allocate fresh visible terminal
/// windows. `CREATE_NO_WINDOW` alone gives the relay an invisible console that descendants inherit, while
/// `CREATE_NEW_PROCESS_GROUP` isolates it from parent Ctrl+C signals (matching `cli/src/relay/windows-launch.ts`).
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_detach_flags(breakaway: bool) -> u32 {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let mut flags = CREATE_NEW_PROCESS_GROUP | browse_core::sys::CREATE_NO_WINDOW;
    if breakaway {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    flags
}

#[cfg(windows)]
fn detach_flags(command: &mut Command, breakaway: bool) {
    use std::os::windows::process::CommandExt;
    // Calling this again overwrites the flags, so the retry drops only breakaway.
    command.creation_flags(windows_detach_flags(breakaway));
}

fn send(method: &str, path: &str, extra: &[(&str, &str)], body: Option<&[u8]>, timeout: Option<Duration>) -> Result<http::Response, http::Error> {
    send_at(&relay_api::endpoint(), method, path, extra, body, timeout)
}

fn send_at(endpoint: &str, method: &str, path: &str, extra: &[(&str, &str)], body: Option<&[u8]>, timeout: Option<Duration>) -> Result<http::Response, http::Error> {
    let auth = format!("Bearer {}", relay_api::token().unwrap_or_default());
    // The relay stops the calls of a process that is gone.
    let pid = std::process::id().to_string();
    let mut headers = vec![("Authorization", auth.as_str()), ("OpenCode-Browser-Client-Pid", pid.as_str())];
    headers.extend_from_slice(extra);
    http::request(endpoint, method, path, &headers, body, timeout)
}

/// An authorized request to the relay. A relay that is gone (restarted for an update, crashed) is started again and
/// the request retried once; a non-GET request that may have reached the relay is never repeated, while an idempotent
/// GET also retries once on a dropped connection (e.g. a relay restart mid-long-poll). A relay still starting or
/// stopping for an update answers 503 before running anything, so that answer is retried until the new one is up.
fn authorized(method: &str, path: &str, extra: &[(&str, &str)], body: Option<&[u8]>, timeout: Option<Duration>) -> anyhow::Result<Value> {
    ensure()?;
    let mut retried = false;
    let mut restarting = 0;
    loop {
        let response = match send(method, path, extra, body, timeout) {
            Err(http::Error::Unreachable(_)) if !retried => {
                retried = true;
                ensure()?;
                continue;
            }
            Err(http::Error::Io(_)) if !retried && method == "GET" => {
                retried = true;
                ensure()?;
                continue;
            }
            other => other,
        }
        .map_err(|error| anyhow!("the browse relay at {} failed: {error}", relay_api::endpoint()))?;
        let value: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        let waiting = response.status == 503 && matches!(value["code"].as_str(), Some("relay-starting" | "relay-restarting"));
        if waiting && restarting < 30 {
            restarting += 1;
            std::thread::sleep(Duration::from_millis(100));
            ensure()?;
            continue;
        }
        if !(200..300).contains(&response.status) {
            let message = value
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| String::from_utf8_lossy(&response.body).into_owned());
            bail!("relay answered {}: {}", response.status, message.trim());
        }
        return Ok(value);
    }
}

/// The header naming the MCP client, when there is one, and the tools it asked for (`browse mcp --tools`): the relay
/// decides its tools and instructions by them.
fn client_header<'a>(client: Option<&'a str>, requested: Option<&'a str>) -> Vec<(&'static str, &'a str)> {
    let mut headers: Vec<_> = client.map(|name| (browse_core::CLIENT_HEADER, name)).into_iter().collect();
    headers.extend(requested.map(|surface| (browse_core::TOOLS_HEADER, surface)));
    headers
}

/// A running relay's tools for `client`, without starting a relay if none is running or it stops mid-request.
pub fn tools_if_running(client: Option<&str>, requested: Option<&str>) -> Option<Vec<ToolSpec>> {
    let (endpoint, Probe::Running(_)) = probe_endpoint() else {
        return None;
    };
    let response = send_at(&endpoint, "GET", "/tools", &client_header(client, requested), None, Some(Duration::from_secs(10))).ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    serde_json::from_slice(&response.body).ok()
}

pub fn call(request: &ToolCallRequest, client: Option<&str>) -> anyhow::Result<ToolOutput> {
    call_keyed(request, client, None)
}

/// [call], with a key for the call (browse_core::CALL_HEADER) that [cancel] can stop it by.
pub fn call_keyed(request: &ToolCallRequest, client: Option<&str>, key: Option<&str>) -> anyhow::Result<ToolOutput> {
    let body = serde_json::to_vec(request)?;
    let mut headers = client_header(client, None);
    if let Some(key) = key {
        headers.push((browse_core::CALL_HEADER, key));
    }
    Ok(serde_json::from_value(authorized("POST", "/tools/call", &headers, Some(&body), None)?)?)
}

/// Stops the call [call_keyed] started with `key`, or the call when it starts, if it hasn't yet.
pub fn cancel(key: &str) -> anyhow::Result<()> {
    let body = serde_json::to_vec(&serde_json::json!({ "call": key }))?;
    authorized("POST", "/tools/cancel", &[], Some(&body), Some(Duration::from_secs(10)))?;
    Ok(())
}

/// Polls `GET /events/handoff` on the running relay for finished handoff events.
pub fn poll_handoff_events(
    cursor: Option<&str>,
    handoff_id: Option<&str>,
    tab: Option<i64>,
    max_age_ms: Option<u64>,
    wait_ms: u64,
) -> anyhow::Result<Value> {
    let mut query = Vec::new();
    if let Some(cursor) = cursor {
        query.push(format!("cursor={}", percent_encode(cursor)));
    }
    if let Some(handoff_id) = handoff_id {
        query.push(format!("handoffId={}", percent_encode(handoff_id)));
    }
    if let Some(tab) = tab {
        query.push(format!("tab={tab}"));
    }
    if let Some(max_age_ms) = max_age_ms {
        query.push(format!("maxAgeMs={max_age_ms}"));
    }
    query.push(format!("waitMs={wait_ms}"));
    let path = format!("/events/handoff?{}", query.join("&"));
    let timeout = Duration::from_millis(wait_ms.saturating_add(10_000));
    authorized("GET", &path, &[], None, Some(timeout))
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The MCP instructions for `client` (with the tools it asked for): the running relay's, else this build's, without
/// starting a relay.
pub fn instructions(client: &str, requested: Option<&str>) -> String {
    let running = match probe() {
        Probe::Running(_) => authorized("GET", "/instructions", &client_header(Some(client), requested), None, Some(Duration::from_secs(10))).ok(),
        _ => None,
    };
    running
        .and_then(|v| v["instructions"].as_str().map(str::to_string))
        .unwrap_or_else(|| browse_relay::surface::instructions(client, requested).to_string())
}

/// The MCP skill body for `client` (with the tools it asked for): the running relay's, else this build's, without
/// starting a relay.
pub fn skill(client: &str, requested: Option<&str>) -> String {
    let running = match probe() {
        Probe::Running(_) => authorized("GET", "/skill", &client_header(Some(client), requested), None, Some(Duration::from_secs(10))).ok(),
        _ => None,
    };
    running
        .and_then(|v| v["skill"].as_str().map(str::to_string))
        .unwrap_or_else(|| browse_relay::surface::skill(client, requested).to_string())
}

/// The extension's state (`connected`, `pairingState`, `nextStep`, browsers, tabs) when a relay is running.
/// `waiting` tells the relay an install is waiting for the extension to come.
pub fn extension_status(waiting: bool) -> Option<Value> {
    let Probe::Running(_) = probe() else { return None };
    let extra: &[(&str, &str)] = if waiting { &[("X-Browse-Install", "waiting")] } else { &[] };
    authorized("GET", "/extension/status", extra, None, Some(Duration::from_secs(10))).ok()
}

/// `POST /drivers/<action>` (connect, disconnect) on the running relay (started when none is): the HTTP status and the
/// JSON answer, errors included, so the caller can tell a busy browser from a refused one.
pub fn drivers(action: &str, body: &Value) -> anyhow::Result<(u16, Value)> {
    ensure()?;
    let bytes = serde_json::to_vec(body)?;
    let response = send("POST", &format!("/drivers/{action}"), &[], Some(&bytes), Some(Duration::from_secs(90)))
        .map_err(|error| anyhow!("the browse relay at {} failed: {error}", relay_api::endpoint()))?;
    Ok((response.status, serde_json::from_slice(&response.body).unwrap_or(Value::Null)))
}

/// `POST /tabs/show` on the running relay: brings a tab with a handoff waiting to the front (`tab` None: the only
/// one). The HTTP status and the JSON answer, errors included. None when no relay is running: then nothing waits.
pub fn show_tab(tab: Option<&str>) -> anyhow::Result<Option<(u16, Value)>> {
    let Probe::Running(_) = probe() else { return Ok(None) };
    let tab = tab.map(|tab| tab.parse::<i64>().map_or_else(|_| Value::from(tab), Value::from));
    let bytes = serde_json::to_vec(&serde_json::json!({ "tab": tab }))?;
    let response = send("POST", "/tabs/show", &[], Some(&bytes), Some(Duration::from_secs(15)))
        .map_err(|error| anyhow!("the browse relay at {} failed: {error}", relay_api::endpoint()))?;
    Ok(Some((response.status, serde_json::from_slice(&response.body).unwrap_or(Value::Null))))
}

/// Updates the running relay's preferred browser live without restarting it (the relay also persists `config.json`).
/// Returns `Ok(None)` when no relay is running, or `Ok(Some(saved))` when the running relay applied the change.
pub fn set_preferred_browser(browser: Option<&str>) -> anyhow::Result<Option<Option<String>>> {
    let Probe::Running(_) = probe() else { return Ok(None) };
    let body = serde_json::to_vec(&serde_json::json!({ "preferredBrowser": browser }))?;
    let answer = authorized("POST", "/config", &[], Some(&body), Some(Duration::from_secs(10)))?;
    Ok(Some(answer.get("preferredBrowser").and_then(Value::as_str).map(str::to_owned)))
}

/// Drops a revoked browser's connection right away.
pub fn drop_browser(key: &str) {
    if let Probe::Running(_) = probe() {
        let body = serde_json::json!({ "key": key }).to_string();
        let _ = authorized("POST", "/extension/revoke", &[], Some(body.as_bytes()), Some(Duration::from_secs(10)));
    }
}

/// The tools this build links in, for listing them without a relay.
pub fn local_tools() -> Vec<std::sync::Arc<dyn browse_core::Tool>> {
    let mut tools = browse_relay::tools();
    tools.extend(browse_page::tools());
    tools.extend(browse_capture::tools());
    let execute = browse_script::tools(&tools);
    tools.extend(execute);
    tools
}

pub fn local_specs() -> Vec<ToolSpec> {
    local_tools().iter().map(|tool| tool.spec()).collect()
}

/// A running relay's tools for `client` (authoritative), else this build's, without starting a relay. `requested` is
/// the tools the client asked for (`browse mcp --tools`).
pub fn specs(client: Option<&str>, requested: Option<&str>) -> Vec<ToolSpec> {
    // Without a relay no browser says which Labs features are on, so only OPENCODE_BROWSER_LABS applies.
    let local = || {
        let enabled = browse_relay::settings::labs_override();
        browse_relay::surface::labs(browse_relay::surface::tools(client, requested, local_specs()), |lab| enabled.contains(&lab))
    };
    tools_if_running(client, requested).unwrap_or_else(local)
}

/// [specs] for the CLI, with the Labs tools a tool list leaves out while they're off: a CLI call still reaches the
/// tool, which says how to turn its feature on.
pub fn cli_specs() -> Vec<ToolSpec> {
    with_labs(specs(None, None), local_specs())
}

fn with_labs(mut specs: Vec<ToolSpec>, local: Vec<ToolSpec>) -> Vec<ToolSpec> {
    for (tool, arg, _) in browse_relay::settings::LAB_ARGS {
        let Some(schema) = local.iter().find(|s| s.name == tool).and_then(|s| s.input_schema["properties"].get(arg)).cloned() else { continue };
        if let Some(props) = specs.iter_mut().find(|s| s.name == tool).and_then(|s| s.input_schema.get_mut("properties")).and_then(|p| p.as_object_mut()) {
            props.entry(arg).or_insert(schema);
        }
    }
    for (tool, action, _) in browse_relay::settings::LAB_ACTIONS {
        if let Some(values) = specs.iter_mut().find(|s| s.name == tool).and_then(|s| s.input_schema.pointer_mut("/properties/action/enum")).and_then(|v| v.as_array_mut())
            && !values.iter().any(|v| v == action)
        {
            values.push(action.into());
        }
    }
    for spec in local {
        if browse_relay::settings::LAB_TOOLS.iter().any(|&(tool, _)| spec.name == tool) && !specs.iter().any(|s| s.name == spec.name) {
            specs.push(spec);
        }
    }
    specs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TypeScript browse relay (0.0.17, which legacy.rs takes over from): no `runtime`, but browse's own shape.
    const OLD_BROWSE: &[u8] = br#"{"version":"0.0.17","buildId":"3f2a1c9d","instanceId":"b1d0c7f0-2f6a-4f43-9d0b-6a1d0f5e8c11","startedAt":"2026-11-01T12:00:00.000Z","pid":4242,"managed":true,"shutdownProtocol":2}"#;
    /// This build's relay.
    const RUST_BROWSE: &[u8] = br#"{"version":"0.1.3","buildId":"9e8d7c6b","instanceId":"0f4a2c11-8b7e-4b4d-9c1e-1a2b3c4d5e6f","startedAt":"2026-11-17T09:30:00.000Z","pid":5150,"managed":true,"shutdownProtocol":2,"runtime":"rust"}"#;

    fn browse(body: &[u8]) -> bool {
        matches!(answer(200, body), Answer::Browse(_))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_scope_that_cant_be_created_falls_back_to_a_direct_start() {
        let false_bin = browse_core::sys::on_path("false").expect("false on PATH");
        let true_bin = browse_core::sys::on_path("true").expect("true on PATH");
        // systemd-run exits with an error before it execs the relay: no user systemd or session bus.
        assert!(start_in_scope(&false_bin, &true_bin).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scoped_detects_exec_into_target_and_rejects_script_and_timeout() {
        let sleep_bin = browse_core::sys::on_path("sleep").expect("sleep on PATH");
        // Use this test binary as a distinct-inode target for negative cases: on distros with
        // multi-call coreutils (e.g. uutils/busybox), `sleep` and `false` share one inode.
        let self_bin = std::env::current_exe().expect("current_exe");

        // Run `/bin/sh -c` rather than writing temp executable scripts: a parallel test's `fork()` on Linux can
        // inherit our writable fd before `exec()` and make executing a freshly-written script fail with ETXTBSY.
        // 1. Success: shell launcher execs into `sleep` (distinct inode -> positive dev+ino match).
        let mut ok_cmd = Command::new("/bin/sh");
        ok_cmd.args(["-c", "exec \"$1\" 30", "sh"]).arg(&sleep_bin).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = scoped(ok_cmd, &sleep_bin, Duration::from_secs(2)).expect("exec into target detected");
        let _ = child.kill();
        let _ = child.wait();

        // 2. Script launcher that fails late: exe is /bin/sh (not the launcher AND not the target), so must return None.
        let mut script_cmd = Command::new("/bin/sh");
        script_cmd.args(["-c", "sleep 0.15; exit 1"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        assert!(scoped(script_cmd, &self_bin, Duration::from_secs(2)).is_none(), "failing script must not look started");

        // 3. Timeout: launcher (`sleep`) never execs target (`self_bin`), gets killed and reaped cleanly.
        let mut slow_cmd = Command::new(&sleep_bin);
        slow_cmd.arg("30").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        assert!(scoped(slow_cmd, &self_bin, Duration::from_millis(100)).is_none(), "timed-out launcher falls back");
    }

    #[test]
    fn the_cli_still_finds_a_labs_tool_a_tool_list_leaves_out() {
        let listed = browse_relay::surface::labs(local_specs(), |_| false);
        assert!(!listed.iter().any(|s| s.name == "pdf"), "a tool list hides a Labs tool that's off");
        let cli = with_labs(listed, local_specs());
        assert_eq!(cli.iter().filter(|s| s.name == "pdf").count(), 1);
        let all = with_labs(local_specs(), local_specs());
        assert_eq!(all.len(), local_specs().len(), "a listed Labs tool isn't added twice");
        let click = |list: &[ToolSpec]| list.iter().find(|s| s.name == "click").unwrap().input_schema["properties"].get("hold").is_some();
        assert!(!click(&browse_relay::surface::labs(local_specs(), |_| false)), "a tool list hides a Labs argument that's off");
        assert!(click(&cli), "the CLI still takes it");
        let type_keys: Vec<&str> = cli.iter().find(|s| s.name == "type").unwrap().input_schema["properties"].as_object().unwrap().keys().map(String::as_str).collect();
        let shift_enter = type_keys.iter().position(|&k| k == "shiftEnter").expect("type has shiftEnter");
        let frame = type_keys.iter().position(|&k| k == "frame").expect("type has frame");
        assert!(shift_enter < frame, "type.shiftEnter must precede type.frame: {type_keys:?}");
        let restrict = |list: &[ToolSpec]| list.iter().find(|s| s.name == "tabs").unwrap().input_schema["properties"]["action"]["enum"].as_array().unwrap().iter().any(|v| v == "restrict");
        assert!(!restrict(&browse_relay::surface::labs(local_specs(), |_| false)), "a tool list hides a Labs action that's off");
        assert!(restrict(&cli), "the CLI still takes it");
        assert_eq!(with_labs(local_specs(), local_specs()).iter().find(|s| s.name == "tabs").unwrap().input_schema["properties"]["action"]["enum"], local_specs().iter().find(|s| s.name == "tabs").unwrap().input_schema["properties"]["action"]["enum"], "a listed Labs action isn't added twice");
    }

    #[test]
    fn an_older_browse_relay_is_still_recognised() {
        assert!(browse(OLD_BROWSE));
        assert!(crate::legacy::is_legacy(&serde_json::from_slice(OLD_BROWSE).unwrap()));
        assert!(browse(RUST_BROWSE));
        assert!(!crate::legacy::is_legacy(&serde_json::from_slice(RUST_BROWSE).unwrap()));
    }

    #[test]
    fn only_a_starting_relay_reads_as_absent() {
        // This build's answer, and the TypeScript relay's from the first relay commit (cli/src/relay.ts, 3eb1f8e).
        assert!(matches!(answer(503, br#"{"error":"browse relay is starting","code":"relay-starting"}"#), Answer::Starting));
        assert!(matches!(answer(503, br#"{"error":"OpenCode Browser relay is starting","code":"relay-starting"}"#), Answer::Starting));
        // Another program's 503 is foreign: it holds the port, so an unpinned relay moves on rather than waiting.
        assert!(matches!(answer(503, br#"{"error":"unavailable"}"#), Answer::Other));
    }

    #[test]
    fn windows_relay_detach_flags_never_combine_detached_process_with_create_no_window() {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const CREATE_NO_WINDOW: u32 = browse_core::sys::CREATE_NO_WINDOW;

        for breakaway in [false, true] {
            let flags = windows_detach_flags(breakaway);
            assert_ne!(flags & CREATE_NO_WINDOW, 0, "CREATE_NO_WINDOW must be set");
            assert_ne!(flags & CREATE_NEW_PROCESS_GROUP, 0, "CREATE_NEW_PROCESS_GROUP must be set");
            assert_eq!(flags & DETACHED_PROCESS, 0, "DETACHED_PROCESS causes Windows to ignore CREATE_NO_WINDOW");
            assert_eq!(flags & CREATE_NEW_CONSOLE, 0, "CREATE_NEW_CONSOLE causes Windows to ignore CREATE_NO_WINDOW");
            assert_eq!(flags & CREATE_BREAKAWAY_FROM_JOB != 0, breakaway);
        }
    }
}

