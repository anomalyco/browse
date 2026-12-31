//! Talking to the local relay, and starting it when nothing is listening (cli/src/relay/lifecycle.ts).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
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
    let probe = probe_at(&endpoint);
    (endpoint, probe)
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

const XDG_DIRS: &[(&str, &str)] = &[
    ("XDG_CONFIG_HOME", ".config"), ("XDG_DATA_HOME", ".local/share"), ("XDG_STATE_HOME", ".local/state"),
    ("XDG_CACHE_HOME", ".cache"), ("XDG_BIN_HOME", ".local/bin"),
];

const ABS_ENV_PATHS: &[&str] = &[
    "TMPDIR", "TEMP", "TMP", "SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS", "PNPM_HOME",
    "OPENCODE_BROWSER_NPM_LAUNCHER", "OPENCODE_BROWSER_NPM_NODE", "OPENCODE_BROWSER_NPM_BUN", "OPENCODE_BROWSER_NPM_EXECPATH",
];

// npm (and pnpm) read `npm_config_*` case-insensitively on every platform.
const NPM_ENV_PATHS: &[&str] = &[
    "NPM_CONFIG_USERCONFIG", "NPM_CONFIG_GLOBALCONFIG", "NPM_CONFIG_CAFILE", "NPM_CONFIG_CACHE",
    "NPM_CONFIG_PREFIX", "NPM_CONFIG_LOGS_DIR", "NPM_CONFIG_TMP", "NPM_CONFIG_STORE_DIR",
    "NPM_CONFIG_GLOBAL_DIR", "NPM_CONFIG_GLOBAL_BIN_DIR", "NPM_CONFIG_CACHE_DIR", "NPM_CONFIG_STATE_DIR",
];

fn env_key_eq(name: &OsStr, expected: &str) -> bool {
    if cfg!(windows) { name.to_string_lossy().eq_ignore_ascii_case(expected) } else { name == expected }
}

/// True when an `npm_config_*` path setting contains a `${...}` reference that npm expands before resolving.
fn has_npm_env_ref(name: &OsStr, value: &OsStr) -> bool {
    let key = name.to_string_lossy();
    NPM_ENV_PATHS.iter().any(|&var| key.eq_ignore_ascii_case(var)) && value.to_string_lossy().contains("${")
}

/// True when `name` holds a non-empty cwd-relative path (leaving `~`-prefixed npm paths to npm's own home expansion).
fn needs_abs_path(name: &OsStr, value: &OsStr) -> bool {
    if value.is_empty() || Path::new(value).is_absolute() { return false; }
    if ABS_ENV_PATHS.iter().any(|&var| env_key_eq(name, var)) { return true; }
    let key = name.to_string_lossy();
    let val = value.to_string_lossy();
    NPM_ENV_PATHS.iter().any(|&var| key.eq_ignore_ascii_case(var))
        && !(val == "~" || val.starts_with("~/") || (cfg!(windows) && val.starts_with("~\\")))
}

fn resolve_absolute(path: &Path, absolutize: &impl Fn(&Path) -> std::io::Result<PathBuf>) -> anyhow::Result<PathBuf> {
    if path.is_absolute() { return Ok(path.to_path_buf()); }
    let resolved = absolutize(path).with_context(|| format!("couldn't resolve {} against the current directory", path.display()))?;
    if !resolved.is_absolute() { bail!("couldn't resolve {} to an absolute path", path.display()); }
    Ok(resolved)
}

/// Resolves relative path-list entries against the caller's directory. When `empty_is_cwd` is true (POSIX `PATH`),
/// empty segments and an empty list mean `.`; otherwise (e.g. `SSL_CERT_DIR`, Windows `PATH`) empty segments stay
/// empty. Returns `Ok(None)` when a resolved entry cannot be joined (e.g. contains `:` on Unix).
fn resolve_path_list(value: &OsStr, empty_is_cwd: bool, absolutize: &impl Fn(&Path) -> std::io::Result<PathBuf>) -> anyhow::Result<Option<OsString>> {
    if !empty_is_cwd && value.is_empty() { return Ok(Some(OsString::new())); }
    let (mut changed, mut entries) = (false, Vec::new());
    for entry in std::env::split_paths(value) {
        if entry.is_absolute() || (!empty_is_cwd && entry.as_os_str().is_empty()) {
            entries.push(entry);
        } else {
            let target = if entry.as_os_str().is_empty() { Path::new(".") } else { entry.as_path() };
            entries.push(resolve_absolute(target, absolutize)?);
            changed = true;
        }
    }
    Ok(if !changed { Some(value.to_os_string()) } else { std::env::join_paths(entries).ok() })
}

/// Resolves a program path with a directory component (e.g. `./browse`); leaves bare names for `PATH` lookup.
fn resolve_program(program: &Path, absolutize: &impl Fn(&Path) -> std::io::Result<PathBuf>) -> anyhow::Result<PathBuf> {
    if program.is_absolute() || !program.parent().is_some_and(|p| !p.as_os_str().is_empty()) { return Ok(program.to_path_buf()); }
    resolve_absolute(program, absolutize)
}

/// True when `firefox.json` records a non-empty relative profile path, which the relay resolves against its cwd.
fn has_relative_firefox_profile(paths: &browse_relay::paths::Paths) -> bool {
    browse_relay::firefox::read_recorded(paths).iter().any(|entry| !entry.profile.as_os_str().is_empty() && !entry.profile.is_absolute())
}

fn path_list_is_absolute(value: &OsStr, empty_is_cwd: bool) -> bool {
    std::env::split_paths(value).all(|entry| entry.is_absolute() || (!empty_is_cwd && entry.as_os_str().is_empty()))
}

type Env = Vec<(OsString, OsString)>;

/// Filters the environment to the relay's allowlist and returns the target state directory, or `None` (leaving the
/// filtered environment untouched so the caller's cwd stays valid) when `OPENCODE_BROWSER_HOME` is relative,
/// `firefox.json` records a relative profile, or a resolved path list cannot be represented.
fn prepare_env_and_state(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    home: Option<&Path>,
    absolutize: &impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> anyhow::Result<(Env, Option<PathBuf>)> {
    let mut filtered = Vec::new();
    let (mut browser_home, mut xdg_data, mut xdg_state) = (None, None, None);
    let mut has_xdg = [false; XDG_DIRS.len()];
    for (name, value) in vars {
        let upper = name.to_string_lossy().to_uppercase();
        // The package managers' own settings, for a global install's updates.
        let npm = ["NPM_CONFIG_", "BUN_", "PNPM_", "YARN_", "VOLTA_", "COREPACK_"].iter().any(|p| upper.starts_with(p)) || upper == "NODE_EXTRA_CA_CERTS";
        if !(ENV_NAMES.contains(&upper.as_str()) || upper.starts_with("OPENCODE_BROWSER_") || upper.starts_with("LC_") || npm) { continue; }
        if env_key_eq(&name, "OPENCODE_BROWSER_HOME") { browser_home = (!value.is_empty()).then(|| PathBuf::from(&value)); }
        for (index, &(var, _)) in XDG_DIRS.iter().enumerate() {
            if env_key_eq(&name, var) && Path::new(&value).is_absolute() {
                has_xdg[index] = true;
                if var == "XDG_DATA_HOME" { xdg_data = Some(PathBuf::from(&value)); }
                if var == "XDG_STATE_HOME" { xdg_state = Some(PathBuf::from(&value)); }
            }
        }
        filtered.push((name, value));
    }
    if browser_home.as_ref().is_some_and(|root| !root.is_absolute()) { return Ok((filtered, None)); }
    let (data, state, pin_cwd) = if let Some(root) = browser_home {
        (root.clone(), root, None)
    } else {
        let abs_home = home.filter(|dir| dir.is_absolute());
        let cwd = (abs_home.is_none() && !has_xdg.iter().all(|&p| p)).then(|| resolve_absolute(Path::new("."), absolutize)).transpose()?;
        let base = abs_home.or(cwd.as_deref()).unwrap_or_else(|| Path::new("."));
        let dir = |configured: Option<PathBuf>, fallback: &str| configured.unwrap_or_else(|| base.join(fallback)).join("browse");
        (dir(xdg_data, ".local/share"), dir(xdg_state, ".local/state"), cwd)
    };
    if filtered.iter().any(|(name, value)| has_npm_env_ref(name, value)) { return Ok((filtered, None)); }
    if has_relative_firefox_profile(&browse_relay::paths::Paths::rooted(data)) { return Ok((filtered, None)); }
    let mut kept = Vec::with_capacity(filtered.len());
    for (name, value) in &filtered {
        let resolved = if needs_abs_path(name, value) {
            resolve_absolute(Path::new(value), absolutize)?.into_os_string()
        } else if env_key_eq(name, "PATH") {
            let Some(joined) = resolve_path_list(value, !cfg!(windows), absolutize)? else { return Ok((filtered, None)) };
            joined
        } else if env_key_eq(name, "SSL_CERT_DIR") {
            let Some(joined) = resolve_path_list(value, false, absolutize)? else { return Ok((filtered, None)) };
            joined
        } else {
            value.clone()
        };
        kept.push((name.clone(), resolved));
    }
    // `Paths::from_env` and `bin_root` fall back to `.` without an absolute home; pin missing XDG roots before chdir.
    if let Some(cwd) = pin_cwd {
        for (_, &(var, fallback)) in XDG_DIRS.iter().enumerate().filter(|&(i, _)| !has_xdg[i]) {
            kept.retain(|(name, _)| !env_key_eq(name, var));
            kept.push((OsString::from(var), cwd.join(fallback).into_os_string()));
        }
    }
    Ok((kept, Some(state)))
}

/// Ensures the relay's state directory exists (0700 on Unix), falling back to an existing absolute home directory.
fn prepare_working_dir(state: &Path, home: Option<&Path>) -> anyhow::Result<PathBuf> {
    browse_relay::paths::ensure_private_dir(state).map(|()| state.to_path_buf()).or_else(|error| {
        home.filter(|dir| dir.is_absolute() && dir.is_dir())
            .map(Path::to_path_buf)
            .ok_or(error)
            .with_context(|| format!("couldn't prepare the browse relay working directory {}", state.display()))
    })
}

fn can_enter_working_dir(paths: &browse_relay::paths::Paths, bin_root: &Path, vars: impl IntoIterator<Item = (OsString, OsString)>) -> bool {
    [&paths.config, &paths.data, &paths.state, &paths.cache].iter().all(|path| path.is_absolute())
        && bin_root.is_absolute()
        && vars.into_iter().all(|(name, value)| {
            !has_npm_env_ref(&name, &value)
                && !needs_abs_path(&name, &value)
                && (!env_key_eq(&name, "PATH") || path_list_is_absolute(&value, !cfg!(windows)))
                && (!env_key_eq(&name, "SSL_CERT_DIR") || path_list_is_absolute(&value, false))
        })
        && !has_relative_firefox_profile(paths)
}

/// Moves a managed relay into its working directory when its roots, path env vars, and recorded Firefox profiles are
/// already absolute, so an auto-update restart launched by an older relay binary also drops the caller's folder.
pub(crate) fn enter_working_dir() {
    let home = browse_core::files::home_dir();
    let paths = relay_api::paths();
    if can_enter_working_dir(&paths, &relay_api::bin_root(), std::env::vars_os())
        && let Ok(dir) = prepare_working_dir(&paths.state, home.as_deref())
        && std::env::current_dir().ok().as_deref() != Some(dir.as_path())
    {
        let _ = std::env::set_current_dir(dir);
    }
}

/// Starts `<executable> serve` detached in the relay's state directory (unless relative state/profile paths require
/// keeping the caller's directory), with only the environment it needs (never the agent's API keys).
pub fn start_from(executable: &Path) -> anyhow::Result<()> {
    let absolutize = |path: &Path| std::path::absolute(path);
    let home = browse_core::files::home_dir();
    let (env, state) = prepare_env_and_state(std::env::vars_os(), home.as_deref(), &absolutize)?;
    let (executable, working_dir) = match state {
        Some(state) => (resolve_program(executable, &absolutize)?, Some(prepare_working_dir(&state, home.as_deref())?)),
        None => (executable.to_path_buf(), None),
    };
    #[cfg(target_os = "linux")]
    if let Some(systemd_run) = systemd_run()
        && let Ok(systemd_run) = if working_dir.is_some() { resolve_program(&systemd_run, &absolutize) } else { Ok(systemd_run) }
        && let Some(child) = start_in_scope(&systemd_run, &executable, working_dir.as_deref(), &env)
    {
        reap(child);
        return Ok(());
    }
    let mut command = build_relay_command(&executable, working_dir.as_deref(), &env);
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

/// `program` with stdio closed, optional `working_dir`, and the prepared relay environment.
fn build_relay_command(program: &Path, working_dir: Option<&Path>, env: &[(OsString, OsString)]) -> Command {
    let mut command = Command::new(program);
    command.env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(dir) = working_dir {
        command.current_dir(dir);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    // Started by browse, not a person in a terminal: it may restart itself onto an update (serve.rs).
    command.env("OPENCODE_BROWSER_MANAGED_RELAY", "1");
    command
}

/// `systemd-run --user --scope` wrapping `executable serve`. `--scope` keeps `systemd-run`'s own cwd and execs
/// `executable` in place across all systemd versions (`--working-directory=` was only honored in `--scope` in 252).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn build_scope_command(systemd_run: &Path, executable: &Path, working_dir: Option<&Path>, env: &[(OsString, OsString)]) -> Command {
    let mut command = build_relay_command(systemd_run, working_dir, env);
    command.args(["--user", "--scope", "--collect", "--quiet", "--description=browse relay", "--"]).arg(executable).arg("serve");
    command
}

/// `systemd-run` when this is a systemd machine. A process group doesn't leave the caller's cgroup, so when systemd
/// stops the scope an agent runs in (desktop apps start each agent session in its own), the relay would go with it.
#[cfg(target_os = "linux")]
fn systemd_run() -> Option<PathBuf> {
    if !Path::new("/run/systemd/system").is_dir() {
        return None;
    }
    browse_core::sys::on_path("systemd-run")
}

/// Starts the relay in a transient scope of its own under the user's systemd, so it outlives the caller's scope.
/// `systemd-run --scope` creates the scope and then execs the relay in place; None when it exited (or hung) before
/// that, e.g. with no user systemd or session bus, and the caller then starts the relay directly.
#[cfg(target_os = "linux")]
fn start_in_scope(systemd_run: &Path, executable: &Path, working_dir: Option<&Path>, env: &[(OsString, OsString)]) -> Option<std::process::Child> {
    let mut command = build_scope_command(systemd_run, executable, working_dir, env);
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

/// Names the OpenCode session a request comes from. The relay reads it only beside a client header saying OpenCode,
/// so nobody else's requests carry it.
fn session_headers<'a>(client: Option<&'a str>, session: Option<&'a browse_core::SessionId>) -> Vec<(&'static str, &'a str)> {
    let mut headers = client_header(client, None);
    if let Some(session) = session.filter(|_| client.is_some_and(browse_relay::surface::is_opencode)) {
        headers.push((browse_core::SESSION_HEADER, session.as_str()));
    }
    headers
}

pub fn call(request: &ToolCallRequest, client: Option<&str>) -> anyhow::Result<ToolOutput> {
    call_keyed(request, client, None, None)
}

/// [call], with a key for the call (browse_core::CALL_HEADER) that [cancel] can stop it by.
pub fn call_keyed(request: &ToolCallRequest, client: Option<&str>, session: Option<&browse_core::SessionId>, key: Option<&str>) -> anyhow::Result<ToolOutput> {
    let body = serde_json::to_vec(request)?;
    let mut headers = session_headers(client, session);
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
    from: Option<(&str, &browse_core::SessionId)>,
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
    let headers = from.map(|(client, session)| session_headers(Some(client), Some(session))).unwrap_or_default();
    authorized("GET", &path, &headers, None, Some(timeout))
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
        let working_dir = std::path::absolute(std::env::temp_dir()).expect("absolute temp dir");
        // systemd-run exits with an error before it execs the relay: no user systemd or session bus.
        assert!(start_in_scope(&false_bin, &true_bin, Some(&working_dir), &[]).is_none());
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
    fn a_session_travels_only_beside_an_opencode_client() {
        let session = browse_core::SessionId::parse("ses_1").unwrap();
        let both = [(browse_core::CLIENT_HEADER, "opencode"), (browse_core::SESSION_HEADER, "ses_1")];
        assert_eq!(session_headers(Some("opencode"), Some(&session)), both);
        assert_eq!(session_headers(Some("claude-code"), Some(&session)), [(browse_core::CLIENT_HEADER, "claude-code")]);
        assert!(session_headers(None, Some(&session)).is_empty());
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

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let base = std::path::absolute(std::env::temp_dir()).expect("absolute temp dir");
            let dir = base.join(format!("browse-relay-test-{name}-{}-{}", std::process::id(), crate::session::random_u64()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn absolutize_in(base: &Path) -> impl Fn(&Path) -> std::io::Result<PathBuf> + '_ {
        move |path: &Path| {
            let mut out = base.to_path_buf();
            for component in path.components() {
                if component != std::path::Component::CurDir {
                    out.push(component);
                }
            }
            Ok(out)
        }
    }

    fn env_of(command: &Command, key: &str) -> Option<OsString> {
        command.get_envs().find_map(|(name, value)| env_key_eq(name, key).then(|| value.map(OsStr::to_os_string)).flatten())
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        items.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect()
    }

    #[test]
    fn relay_command_creates_private_state_dir_and_sets_absolute_current_dir() {
        let tmp = TempDir::new("state-dir");
        let home = tmp.0.join("home");
        let cwd = tmp.0.join("project");
        let abs = absolutize_in(&cwd);
        let vars = pairs(&[
            ("HOME", home.to_str().unwrap()),
            ("XDG_STATE_HOME", "relative/state"),
            ("XDG_DATA_HOME", "relative/data"),
            ("XDG_BIN_HOME", "relative/bin"),
            ("OPENAI_API_KEY", "secret"),
        ]);

        let (env, state) = prepare_env_and_state(vars, Some(&home), &abs).unwrap();
        let expected = home.join(".local/state").join("browse");
        assert_eq!(state.as_deref(), Some(expected.as_path()));
        let working_dir = prepare_working_dir(&state.unwrap(), Some(&home)).unwrap();
        assert_eq!(working_dir, expected);
        assert!(working_dir.is_absolute() && working_dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&working_dir).unwrap().permissions().mode() & 0o777, 0o700);
        }

        let command = build_relay_command(Path::new("browse"), Some(&working_dir), &env);
        assert_eq!(command.get_current_dir(), Some(expected.as_path()));
        // Relative XDG_* entries are ignored by Paths::from_env and must stay untouched.
        assert_eq!(env_of(&command, "XDG_STATE_HOME"), Some(OsString::from("relative/state")));
        assert_eq!(env_of(&command, "XDG_DATA_HOME"), Some(OsString::from("relative/data")));
        assert_eq!(env_of(&command, "XDG_BIN_HOME"), Some(OsString::from("relative/bin")));
        assert_eq!(env_of(&command, "OPENAI_API_KEY"), None);
        assert_eq!(env_of(&command, "OPENCODE_BROWSER_MANAGED_RELAY"), Some(OsString::from("1")));

        let custom = tmp.0.join("custom-state");
        let (_, custom_state) = prepare_env_and_state(pairs(&[("XDG_STATE_HOME", custom.to_str().unwrap())]), Some(&home), &abs).unwrap();
        assert_eq!(custom_state, Some(custom.join("browse")));
    }

    #[test]
    fn relay_command_keeps_cwd_for_relative_browser_home_and_resolves_program() {
        let tmp = TempDir::new("rel-home");
        let home = tmp.0.join("home");
        let cwd = tmp.0.join("project");
        let abs = absolutize_in(&cwd);
        let fail = |_: &Path| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing cwd"));

        // Relative OPENCODE_BROWSER_HOME keeps caller cwd and leaves env untouched (even without a resolvable cwd).
        let (env, state) = prepare_env_and_state(pairs(&[("OPENCODE_BROWSER_HOME", ".browse"), ("TMPDIR", "rel-tmp")]), Some(&home), &fail).unwrap();
        assert_eq!(state, None);
        let command = build_relay_command(Path::new("./bin/browse"), None, &env);
        assert_eq!(command.get_current_dir(), None);
        assert_eq!(env_of(&command, "OPENCODE_BROWSER_HOME"), Some(OsString::from(".browse")));
        assert_eq!(env_of(&command, "TMPDIR"), Some(OsString::from("rel-tmp")));

        // Empty OPENCODE_BROWSER_HOME is ignored, matching Paths::from_env.
        let (empty_env, empty_state) = prepare_env_and_state(pairs(&[("OPENCODE_BROWSER_HOME", "")]), Some(&home), &abs).unwrap();
        assert_eq!(empty_state, Some(home.join(".local/state").join("browse")));
        let empty_cmd = build_relay_command(Path::new("browse"), empty_state.as_deref(), &empty_env);
        assert_eq!(env_of(&empty_cmd, "OPENCODE_BROWSER_HOME"), Some(OsString::new()));

        // Absolute OPENCODE_BROWSER_HOME becomes the relay's state dir.
        let abs_root = tmp.0.join("abs-browse");
        let (_, abs_state) = prepare_env_and_state(pairs(&[("OPENCODE_BROWSER_HOME", abs_root.to_str().unwrap())]), Some(&home), &fail).unwrap();
        assert_eq!(abs_state, Some(abs_root));

        assert_eq!(resolve_program(Path::new("./bin/browse"), &abs).unwrap(), cwd.join("bin").join("browse"));
        assert_eq!(resolve_program(Path::new("browse"), &fail).unwrap(), PathBuf::from("browse"));
        assert!(resolve_program(Path::new("./bin/browse"), &fail).is_err());
    }

    #[test]
    fn relay_command_keeps_cwd_for_relative_firefox_profile_without_mutating_it() {
        let tmp = TempDir::new("ff-guard");
        let root = tmp.0.join("browse");
        let paths = browse_relay::paths::Paths::rooted(root.clone());
        let fail = |_: &Path| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing cwd"));
        let record = |app: &str, profile: &str, endpoint: Option<&str>| browse_relay::firefox::RecordedFirefox {
            app: app.into(),
            exe: PathBuf::from("/usr/bin/firefox"),
            profile: PathBuf::from(profile),
            endpoint: endpoint.map(str::to_owned),
            dedicated: false,
            headless: false,
            name: None,
            prefs_added: false,
        };

        // Endpoint-only (empty profile) and absolute profile entries still allow changing cwd.
        let abs_profile = tmp.0.join("ff-profile");
        browse_relay::firefox::record(&paths, record("zen", "", Some("ws://127.0.0.1:9222/session"))).unwrap();
        browse_relay::firefox::record(&paths, record("firefox", abs_profile.to_str().unwrap(), None)).unwrap();
        let vars = pairs(&[("OPENCODE_BROWSER_HOME", root.to_str().unwrap())]);
        assert_eq!(prepare_env_and_state(vars.clone(), Some(&tmp.0), &fail).unwrap().1, Some(root.clone()));
        assert!(can_enter_working_dir(&paths, &root.join("bin"), []));

        // Adding a non-empty relative profile keeps cwd and leaves firefox.json and env untouched.
        browse_relay::firefox::record(&paths, record("firefox", ".browse/profiles/firefox", None)).unwrap();
        let before = std::fs::read(browse_relay::firefox::recorded_path(&paths)).unwrap();
        let (env, state) = prepare_env_and_state(
            pairs(&[("OPENCODE_BROWSER_HOME", root.to_str().unwrap()), ("SSL_CERT_FILE", "ca.pem")]),
            Some(&tmp.0),
            &fail,
        )
        .unwrap();
        assert_eq!(state, None);
        assert_eq!(std::fs::read(browse_relay::firefox::recorded_path(&paths)).unwrap(), before);
        assert_eq!(env_of(&build_relay_command(Path::new("browse"), None, &env), "SSL_CERT_FILE"), Some(OsString::from("ca.pem")));
        assert!(!can_enter_working_dir(&paths, &root.join("bin"), []));
    }

    #[test]
    fn relay_command_resolves_relative_path_env_vars_and_guards_managed_restart() {
        let tmp = TempDir::new("temp-path");
        let home = tmp.0.join("home");
        let cwd = tmp.0.join("project");
        let abs_bin = tmp.0.join("abs-bin");
        let abs_certs = tmp.0.join("abs-certs");
        let abs = absolutize_in(&cwd);
        let fail = |_: &Path| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing cwd"));

        let raw_path = std::env::join_paths([abs_bin.as_path(), Path::new("./tools"), Path::new("bin")]).unwrap();
        let raw_ssl_dir = std::env::join_paths([Path::new("certs"), abs_certs.as_path()]).unwrap();
        let vars = vec![
            (OsString::from("TMPDIR"), OsString::from(".")),
            (OsString::from("TEMP"), OsString::from("rel-tmp")),
            (OsString::from("TMP"), OsString::new()),
            (OsString::from("SSL_CERT_FILE"), OsString::from("ca.pem")),
            (OsString::from("SSL_CERT_DIR"), raw_ssl_dir),
            (OsString::from("NODE_EXTRA_CA_CERTS"), OsString::from("./extra.pem")),
            (OsString::from("npm_config_userconfig"), OsString::from("./company.npmrc")),
            (OsString::from("NPM_CONFIG_CAFILE"), OsString::from("./certs/company.pem")),
            (OsString::from("Npm_Config_Cache"), OsString::from("~/.npm")),
            (OsString::from("npm_config_registry"), OsString::from("https://registry.example.test")),
            (OsString::from("OPENCODE_BROWSER_NPM_EXECPATH"), OsString::from("./tools/yarn.cjs")),
            (OsString::from("OPENCODE_BROWSER_NPM_LAUNCHER"), OsString::from("cli.mjs")),
            (OsString::from("OPENCODE_BROWSER_NPM_NODE"), OsString::from("./bin/node")),
            (OsString::from("OPENCODE_BROWSER_NPM_BUN"), OsString::new()),
            (OsString::from("PNPM_HOME"), OsString::from("pnpm")),
            (OsString::from("PATH"), raw_path),
        ];
        let (env, state) = prepare_env_and_state(vars, Some(&home), &abs).unwrap();
        let command = build_relay_command(Path::new("browse"), state.as_deref(), &env);
        for (key, expected) in [
            ("TMPDIR", cwd.clone()),
            ("TEMP", cwd.join("rel-tmp")),
            ("SSL_CERT_FILE", cwd.join("ca.pem")),
            ("NODE_EXTRA_CA_CERTS", cwd.join("extra.pem")),
            ("npm_config_userconfig", cwd.join("company.npmrc")),
            ("NPM_CONFIG_CAFILE", cwd.join("certs").join("company.pem")),
            ("OPENCODE_BROWSER_NPM_EXECPATH", cwd.join("tools").join("yarn.cjs")),
            ("OPENCODE_BROWSER_NPM_LAUNCHER", cwd.join("cli.mjs")),
            ("OPENCODE_BROWSER_NPM_NODE", cwd.join("bin").join("node")),
            ("PNPM_HOME", cwd.join("pnpm")),
        ] {
            assert_eq!(env_of(&command, key).map(PathBuf::from), Some(expected), "{key}");
        }
        assert_eq!(env_of(&command, "Npm_Config_Cache"), Some(OsString::from("~/.npm")));
        assert_eq!(env_of(&command, "npm_config_registry"), Some(OsString::from("https://registry.example.test")));
        assert_eq!(env_of(&command, "TMP"), Some(OsString::new()));
        assert_eq!(env_of(&command, "OPENCODE_BROWSER_NPM_BUN"), Some(OsString::new()));
        assert_eq!(std::env::split_paths(&env_of(&command, "PATH").unwrap()).collect::<Vec<_>>(), vec![abs_bin.clone(), cwd.join("tools"), cwd.join("bin")]);
        assert_eq!(std::env::split_paths(&env_of(&command, "SSL_CERT_DIR").unwrap()).collect::<Vec<_>>(), vec![cwd.join("certs"), abs_certs.clone()]);

        // Empty SSL_CERT_DIR and already-absolute values stay untouched without needing cwd.
        let (env2, state2) = prepare_env_and_state(
            vec![
                (OsString::from("TMPDIR"), abs_certs.clone().into_os_string()),
                (OsString::from("SSL_CERT_DIR"), OsString::new()),
                (OsString::from("PATH"), abs_bin.clone().into_os_string()),
            ],
            Some(&home),
            &fail,
        )
        .unwrap();
        let cmd2 = build_relay_command(Path::new("browse"), state2.as_deref(), &env2);
        assert_eq!(env_of(&cmd2, "SSL_CERT_DIR"), Some(OsString::new()));
        assert_eq!(env_of(&cmd2, "PATH").map(PathBuf::from), Some(abs_bin));

        for (key, val) in [
            ("TMPDIR", "."), ("SSL_CERT_FILE", "ca.pem"), ("SSL_CERT_DIR", "certs"),
            ("NODE_EXTRA_CA_CERTS", "ca.pem"), ("npm_config_userconfig", "./.npmrc"), ("PATH", "./tools"),
        ] {
            assert!(prepare_env_and_state(pairs(&[(key, val)]), Some(&home), &fail).is_err(), "{key}");
        }

        // Managed-restart guard mirrors the same path checks, including case-insensitive npm_config_* names.
        let paths = browse_relay::paths::Paths::rooted(home.clone());
        let bin = home.join("bin");
        assert!(!can_enter_working_dir(&browse_relay::paths::Paths::rooted(PathBuf::from(".browse")), Path::new(".browse/bin"), []));
        assert!(can_enter_working_dir(&paths, &bin, pairs(&[("SSL_CERT_DIR", ""), ("npm_config_userconfig", "~/.npmrc")])));
        for key in ["SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS", "TMPDIR", "PATH", "npm_config_userconfig", "NPM_CONFIG_CAFILE"] {
            assert!(!can_enter_working_dir(&paths, &bin, pairs(&[(key, "rel")])), "{key}");
        }
        // npm expands ${VAR} before resolving paths: keep caller cwd and leave the value untouched.
        let (npm_env, npm_state) = prepare_env_and_state(
            pairs(&[("npm_config_userconfig", "${HOME}/.npmrc"), ("TMPDIR", "rel-tmp")]),
            Some(&home),
            &fail,
        )
        .unwrap();
        assert_eq!(npm_state, None);
        assert_eq!(env_of(&build_relay_command(Path::new("browse"), None, &npm_env), "npm_config_userconfig"), Some(OsString::from("${HOME}/.npmrc")));
        assert!(!can_enter_working_dir(&paths, &bin, pairs(&[("npm_config_userconfig", "${HOME}/.npmrc")])));
        #[cfg(unix)]
        {
            assert!(!can_enter_working_dir(&paths, &bin, pairs(&[("PATH", "")])));
            assert_eq!(PathBuf::from(resolve_path_list(OsStr::new(""), true, &abs).unwrap().unwrap()), cwd);
            let entries: Vec<PathBuf> = std::env::split_paths(&resolve_path_list(OsStr::new(":/usr/bin"), true, &abs).unwrap().unwrap()).collect();
            assert_eq!(entries, vec![cwd.clone(), PathBuf::from("/usr/bin")]);

            // Empty SSL_CERT_DIR segments do NOT mean cwd (never add the caller's project as a CA dir).
            let (ssl_env, ssl_state) = prepare_env_and_state(pairs(&[("SSL_CERT_DIR", "/etc/ssl/certs:")]), Some(&home), &fail).unwrap();
            assert!(ssl_state.is_some());
            assert_eq!(env_of(&build_relay_command(Path::new("browse"), ssl_state.as_deref(), &ssl_env), "SSL_CERT_DIR"), Some(OsString::from("/etc/ssl/certs:")));
            assert!(can_enter_working_dir(&paths, &bin, pairs(&[("SSL_CERT_DIR", "/etc/ssl/certs:")])));
            assert_eq!(
                resolve_path_list(OsStr::new("/etc/ssl/certs::./ca"), false, &abs).unwrap(),
                Some(OsString::from(format!("/etc/ssl/certs::{}", cwd.join("ca").display()))),
            );

            // A cwd containing `:` cannot be joined into a Unix path list: keep caller cwd and original env.
            let colon_cwd = tmp.0.join("project:feature");
            let (kept, state) = prepare_env_and_state(
                pairs(&[("TMPDIR", "rel-tmp"), ("PATH", "./bin:/usr/bin")]),
                Some(&home),
                &absolutize_in(&colon_cwd),
            )
            .unwrap();
            assert_eq!(state, None);
            let cmd = build_relay_command(Path::new("browse"), None, &kept);
            assert_eq!(env_of(&cmd, "PATH"), Some(OsString::from("./bin:/usr/bin")));
            assert_eq!(env_of(&cmd, "TMPDIR"), Some(OsString::from("rel-tmp")));
        }
        #[cfg(windows)]
        {
            assert!(can_enter_working_dir(&paths, &bin, pairs(&[("PATH", "")])));
            assert_eq!(resolve_path_list(OsStr::new(""), false, &fail).unwrap(), Some(OsString::new()));
        }
    }

    #[test]
    fn relay_command_pins_xdg_roots_when_home_is_absent() {
        let tmp = TempDir::new("no-home");
        let cwd = tmp.0.join("caller");
        let abs_data = tmp.0.join("abs-data");
        let abs_bin = tmp.0.join("abs-bin");
        let abs = absolutize_in(&cwd);

        let (env, state) = prepare_env_and_state(
            pairs(&[("XDG_DATA_HOME", abs_data.to_str().unwrap()), ("XDG_STATE_HOME", "rel/state"), ("XDG_BIN_HOME", "rel/bin")]),
            None,
            &abs,
        )
        .unwrap();
        assert_eq!(state, Some(cwd.join(".local/state").join("browse")));
        let command = build_relay_command(Path::new("browse"), state.as_deref(), &env);
        assert_eq!(env_of(&command, "XDG_CONFIG_HOME").map(PathBuf::from), Some(cwd.join(".config")));
        assert_eq!(env_of(&command, "XDG_DATA_HOME").map(PathBuf::from), Some(abs_data));
        assert_eq!(env_of(&command, "XDG_STATE_HOME").map(PathBuf::from), Some(cwd.join(".local/state")));
        assert_eq!(env_of(&command, "XDG_CACHE_HOME").map(PathBuf::from), Some(cwd.join(".cache")));
        assert_eq!(env_of(&command, "XDG_BIN_HOME").map(PathBuf::from), Some(cwd.join(".local/bin")));

        let abs_state = tmp.0.join("abs-state");
        let (env2, state2) = prepare_env_and_state(
            pairs(&[("XDG_STATE_HOME", abs_state.to_str().unwrap()), ("XDG_BIN_HOME", abs_bin.to_str().unwrap())]),
            None,
            &abs,
        )
        .unwrap();
        assert_eq!(state2, Some(abs_state.join("browse")));
        let command2 = build_relay_command(Path::new("browse"), state2.as_deref(), &env2);
        assert_eq!(env_of(&command2, "XDG_DATA_HOME").map(PathBuf::from), Some(cwd.join(".local/share")));
        assert_eq!(env_of(&command2, "XDG_STATE_HOME").map(PathBuf::from), Some(abs_state));
        assert_eq!(env_of(&command2, "XDG_BIN_HOME").map(PathBuf::from), Some(abs_bin));
    }

    #[test]
    fn prepare_working_dir_falls_back_to_home_or_errors_when_state_fails() {
        let tmp = TempDir::new("fallback");
        let blocked = tmp.0.join("blocked");
        std::fs::write(&blocked, "not a directory").unwrap();
        let home = tmp.0.join("home");
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(prepare_working_dir(&blocked, Some(&home)).unwrap(), home);
        assert!(prepare_working_dir(&blocked, Some(&tmp.0.join("missing"))).is_err());
        assert!(prepare_working_dir(&blocked, None).is_err());
    }

    #[test]
    fn scope_command_sets_working_dir_and_uses_resolved_executable() {
        let tmp = TempDir::new("scope");
        let working_dir = tmp.0.join("state");
        let executable = tmp.0.join("bin").join("browse");
        let command = build_scope_command(Path::new("/usr/bin/systemd-run"), &executable, Some(&working_dir), &[]);
        assert_eq!(command.get_program(), OsStr::new("/usr/bin/systemd-run"));
        assert_eq!(command.get_current_dir(), Some(working_dir.as_path()));
        let args: Vec<&OsStr> = command.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("--user"), OsStr::new("--scope"), OsStr::new("--collect"), OsStr::new("--quiet"),
                OsStr::new("--description=browse relay"), OsStr::new("--"), executable.as_os_str(), OsStr::new("serve"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawned_relay_command_runs_in_state_dir_with_absolute_browser_home() {
        let tmp = TempDir::new("spawn");
        let root = tmp.0.join("abs-home");
        let (env, state) = prepare_env_and_state(pairs(&[("OPENCODE_BROWSER_HOME", root.to_str().unwrap())]), Some(&tmp.0), &absolutize_in(&tmp.0)).unwrap();
        let working_dir = prepare_working_dir(&state.unwrap(), Some(&tmp.0)).unwrap();
        let mut command = build_relay_command(Path::new("/bin/sh"), Some(&working_dir), &env);
        let output = command.args(["-c", "pwd && printf '%s\\n' \"$OPENCODE_BROWSER_HOME\""]).stdout(Stdio::piped()).output().unwrap();
        assert!(output.status.success());
        let lines: Vec<String> = String::from_utf8(output.stdout).unwrap().lines().map(str::to_owned).collect();
        let expected = std::fs::canonicalize(&working_dir).unwrap();
        assert_eq!(std::fs::canonicalize(&lines[0]).unwrap(), expected);
        assert_eq!(std::fs::canonicalize(&lines[1]).unwrap(), expected);
    }
}

