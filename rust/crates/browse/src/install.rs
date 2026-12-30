//! `browse install` and `browse uninstall` (cli/src/setup.ts, setup/commands.ts): put browse where it keeps itself
//! up to date, add its MCP server to the agents the user picks, and connect the extension; or take all of that out.
//!
//! Where browse lives depends on how it got here (method.rs), so there is always exactly one browse that updates:
//!   install script   ~/.local/bin/browse is this executable already, and updates itself from the release service
//!   npm/bun/pnpm/yarn/volta global   the package manager's own `browse` shim, which that manager updates; nothing
//!                    is copied (a copy would be a second browse that forks the updates)
//!   pacman / AUR     /usr/bin/browse, managed by pacman; nothing is copied (updates come from pacman / an AUR helper)
//!   npx/bunx/dlx, or a binary run from anywhere else   copied to ~/.local/bin, which then updates itself
//!   checkout build   used where it is; it doesn't update

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::agents::{self, AGENTS, Edit, Location};
use crate::method::{self, Global, Install, Manager};
use crate::relay_api::{self, bin_root};
use crate::setup::{self, McpEdit, tilde};
use crate::{VERSION, browsers, picker, relay, remote, session, update};

#[derive(Default)]
struct Flags {
    requested: Vec<&'static str>,
    all: bool,
    none: bool,
    yes: bool,
    no_open: bool,
    no_wait: bool,
    wait_seconds: Option<u64>,
    no_modify_path: bool,
    remote: bool,
    /// Connect a Firefox-family browser instead of the Chrome extension.
    firefox: bool,
    opencode: Option<PathBuf>,
}

fn parse(args: &[String]) -> anyhow::Result<Flags> {
    let mut flags = Flags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        let mut value = |name: &str| -> anyhow::Result<String> {
            let value = args.get(i).filter(|v| !v.starts_with('-')).cloned().with_context(|| format!("{name} needs a value"))?;
            i += 1;
            Ok(value)
        };
        match arg {
            "-a" | "--agent" => {
                let start = i;
                while let Some(name) = args.get(i).filter(|a| !a.starts_with('-')) {
                    i += 1;
                    match name.as_str() {
                        "*" | "all" => flags.all = true,
                        "none" => flags.none = true,
                        name => match agents::agent_name(name) {
                            Some(agent) if !flags.requested.contains(&agent) => flags.requested.push(agent),
                            Some(_) => {}
                            None => bail!(
                                "Unknown agent {name:?}. Choose from {}, or `none` to add browse to another agent yourself.",
                                AGENTS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
                            ),
                        },
                    }
                }
                if i == start {
                    bail!("{arg} needs at least one agent name (or '*' for all, or 'none')");
                }
            }
            "--all-agents" => flags.all = true,
            "-y" | "--yes" => flags.yes = true,
            "--no-open" => flags.no_open = true,
            "--no-wait" => flags.no_wait = true,
            "--no-modify-path" => flags.no_modify_path = true,
            "--remote" => flags.remote = true,
            "--firefox" => flags.firefox = true,
            "--wait-seconds" => {
                let seconds = value(arg)?.parse::<u64>().ok().filter(|s| (1..=3600).contains(s)).context("--wait-seconds must be between 1 and 3600")?;
                flags.wait_seconds = Some(seconds);
            }
            "--opencode" => flags.opencode = Some(PathBuf::from(value(arg)?)),
            other => bail!("Unknown option {other} for install. Run `browse --help`."),
        }
    }
    if flags.none && (flags.all || !flags.requested.is_empty()) {
        bail!("--agent none can't be combined with agent names");
    }
    if flags.remote && flags.firefox {
        bail!("--remote pairs a browser on another computer; --firefox connects one on this computer. Pick one.");
    }
    Ok(flags)
}

/// Which agents to set up, and whether to ask.
fn plan(locations: &[Location], flags: &Flags, tty: bool, caller: Option<&'static str>, remembered: Option<Vec<&'static str>>) -> (bool, Vec<&'static str>) {
    let detected: Vec<&'static str> = locations.iter().filter(|l| l.installed).map(|l| l.name).collect();
    if flags.none {
        return (false, Vec::new());
    }
    if flags.all {
        return (false, AGENTS.iter().map(|(n, _)| *n).collect());
    }
    if !flags.requested.is_empty() {
        return (false, flags.requested.clone());
    }
    if let Some(caller) = caller {
        return (false, vec![caller]);
    }
    if flags.yes {
        return (false, detected);
    }
    if !tty {
        // Nothing says which agent asked: OpenCode stays the default.
        return (false, detected.into_iter().filter(|n| *n == "opencode").collect());
    }
    let initial = remembered.unwrap_or_else(|| {
        let mut initial = detected;
        if !initial.contains(&"opencode") {
            initial.insert(0, "opencode");
        }
        initial
    });
    (true, initial)
}

/// The shim the package manager put on PATH for this global install, which it keeps pointing at the installed
/// version. Agents run this, so the package manager's updates reach them.
fn global_shim(global: &Global) -> Option<PathBuf> {
    let unix = |dir: &Path| dir.join("browse");
    let candidates: Vec<PathBuf> = match &global.manager {
        Manager::Npm { prefix } => vec![if cfg!(windows) { prefix.join("browse.cmd") } else { unix(&prefix.join("bin")) }],
        Manager::Bun { root } => vec![root.join("bin").join(method::EXECUTABLE)],
        Manager::Pnpm { home } => {
            let name = if cfg!(windows) { "browse.cmd" } else { "browse" };
            vec![home.join(name), home.join("bin").join(name)]
        }
        Manager::Yarn { folder } => {
            let on_path = browsers::on_path("browse").filter(|p| std::fs::canonicalize(p).is_ok_and(|c| c.starts_with(folder)));
            on_path.into_iter().chain([folder.join("node_modules/.bin").join(if cfg!(windows) { "browse.cmd" } else { "browse" })]).collect()
        }
        Manager::Volta { home } => vec![home.join("bin").join(method::EXECUTABLE)],
    };
    candidates.into_iter().find(|c| c.is_file())
}

/// Whether running `file` needs node on PATH (npm's and bun's shims link the launcher, whose shebang is node).
fn needs_node(file: &Path) -> bool {
    if cfg!(windows) {
        return false;
    }
    let target = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    target.extension().is_some_and(|e| e == "mjs" || e == "js")
}

/// Whether `file` is a browse executable: it answers `--version` with a version.
fn is_browse(file: &Path) -> bool {
    let mut command = std::process::Command::new(file);
    command.arg("--version").env("OPENCODE_BROWSER_AUTOSTART", "0").stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let output = browse_core::sys::no_window(&mut command).output();
    output.is_ok_and(|o| {
        let text = String::from_utf8_lossy(&o.stdout);
        let text = text.trim();
        o.status.success() && text.split(['.', '-']).next().is_some_and(|major| !major.is_empty() && major.chars().all(|c| c.is_ascii_digit()))
    })
}

/// How to remove another browse found at `file`, as its path suggests it was installed.
fn removal(file: &Path) -> String {
    removal_with_root(file, Path::new("/"))
}

fn removal_with_root(file: &Path, root: &Path) -> String {
    if let Some(pacman) = method::pacman_install(file, root) {
        return format!("`sudo pacman -R {}`", pacman.package);
    }
    let target = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf()).to_string_lossy().replace('\\', "/");
    let text = format!("{}|{target}", file.to_string_lossy().replace('\\', "/"));
    if text.contains("/.bun/") {
        "`bun remove -g @opencode/browse`".into()
    } else if text.contains("pnpm") {
        "`pnpm remove -g @opencode/browse`".into()
    } else if text.contains("/.volta/") {
        "`volta uninstall @opencode/browse`".into()
    } else if text.contains("yarn") {
        "`yarn global remove @opencode/browse`".into()
    } else if target.contains("@opencode/browse") || target.ends_with(".mjs") {
        "`npm rm -g @opencode/browse`".into()
    } else {
        format!("delete {}", file.display())
    }
}

/// Every `browse` on PATH that isn't `entry`, in PATH order, and whether each comes before it.
fn other_browses(entry: &Path) -> Vec<(PathBuf, bool)> {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mine = canonical(entry);
    let names: &[&str] = if cfg!(windows) { &["browse.exe", "browse.cmd"] } else { &["browse"] };
    let mut seen_mine = false;
    let mut found: Vec<(PathBuf, bool)> = Vec::new();
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        for name in names {
            let file = dir.join(name);
            // A package runner's own temporary install (npx puts its node_modules/.bin on PATH while it runs).
            let temporary = file.to_string_lossy().replace('\\', "/").contains("node_modules/.bin");
            if !file.is_file() || temporary {
                continue;
            }
            if canonical(&file) == mine || file == entry {
                seen_mine = true;
            } else if !found.iter().any(|(f, _)| canonical(f) == canonical(&file)) && is_browse(&file) {
                // Only real browse executables: Debian's xdg-utils ships /usr/bin/browse as an alias of xdg-open.
                found.push((file, !seen_mine));
            }
        }
    }
    found
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn warn_other_browses(entry: &Path, skip: Option<&Path>) {
    for (file, first) in other_browses(entry) {
        if skip.is_some_and(|s| same_file(&file, s)) {
            continue;
        }
        let order = if first { ", ahead of this one on PATH" } else { "" };
        println!("! Another browse is installed at {}{order}. Remove it ({}) so your terminal and your agents run the same browse.", tilde(&file), removal(&file));
    }
}

/// Copies this executable to ~/.local/bin/browse (or $XDG_BIN_HOME), where updates replace it in place.
fn copy_binary() -> anyhow::Result<PathBuf> {
    let target = bin_root().join(method::EXECUTABLE);
    let running = relay::current_exe()?;
    if std::fs::canonicalize(&target).ok() == std::fs::canonicalize(&running).ok() {
        return Ok(target);
    }
    let dir = target.parent().context("no bin folder")?;
    std::fs::create_dir_all(dir)?;
    let staged = dir.join(format!(".browse.{}.new", std::process::id()));
    std::fs::copy(&running, &staged).with_context(|| format!("could not install browse to {}", target.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }
    if cfg!(windows) && target.exists() {
        std::fs::rename(&target, dir.join(format!("browse.exe.old-{}", session::random_u64() as u32)))?;
    }
    std::fs::rename(&staged, &target)?;
    Ok(target)
}

fn self_updating(binary: &Path, flags: &Flags) {
    println!("✓ browse {VERSION} installed ({}). It updates itself from the {} channel.", tilde(binary), update::channel());
    if !flags.no_modify_path
        && let Some(file) = binary.parent().and_then(setup::add_to_path)
    {
        println!("✓ Added {} to your PATH ({file}). Open a new terminal to use `browse` there.", tilde(binary.parent().unwrap_or(binary)));
    }
    warn_other_browses(binary, None);
}

/// A separate self-updating binary that a package-managed install replaces once no agent still runs it.
struct Superseded {
    copy: PathBuf,
    manager: &'static str,
    updates: bool,
}

fn same_executable_for(exec: &str, binary: &Path, windows: bool) -> bool {
    let path = Path::new(exec);
    // A bare name like `browse` resolves through PATH rather than pinning this file; relative paths (such as from a
    // relative OPENCODE_BROWSER_HOME) still have a directory component and pin the file.
    if path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        return false;
    }
    same_file(path, binary) || (windows && path.extension().is_none() && same_file(&path.with_extension("exe"), binary))
}

/// Whether an MCP server entry runs `binary` directly as `browse mcp` (not via `ssh`, `docker`, `env`, or PATH).
/// Separate from `agents::owned`: `browse mcp` ignores extra flags, so an entry we won't rewrite still depends on it.
fn runs_binary(server: &Value, binary: &Path) -> bool {
    let line = agents::command_line(server);
    matches!(line.as_slice(), [exec, sub, ..] if sub == "mcp" && same_executable_for(exec, binary, cfg!(windows)))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Dependents {
    /// Current agent locations whose owned browse entry still runs `binary`.
    current: Vec<&'static str>,
    /// Config files with a custom browse entry running `binary` that `install` won't rewrite.
    manual: Vec<(&'static str, PathBuf)>,
    /// Recorded config files outside the current `locations` whose owned browse entry still runs `binary`.
    historical: Vec<(&'static str, PathBuf)>,
    /// Recorded config files that could not be read or parsed.
    unchecked: Vec<(&'static str, PathBuf)>,
}

impl Dependents {
    fn is_empty(&self) -> bool {
        self.current.is_empty() && self.manual.is_empty() && self.historical.is_empty() && self.unchecked.is_empty()
    }
}

fn read_server(location: &Location) -> anyhow::Result<Option<Value>> {
    if location.name == "opencode" { setup::opencode_server(&location.file) } else { agents::read_current(location) }
}

/// Configured agents (including files recorded by earlier installs) that still run `binary`, or whose recorded config
/// could not be read or parsed.
fn dependents(binary: &Path, locations: &[Location], receipts: &[Value], opencode_configs: &[Value]) -> Dependents {
    let mut deps = Dependents::default();
    let mut seen: Vec<(&'static str, PathBuf)> = Vec::new();
    let is_recorded = |name: &str, file: &Path| {
        if name == "opencode" {
            opencode_configs.iter().filter_map(Value::as_str).any(|f| same_file(Path::new(f), file))
        } else {
            receipts.iter().any(|r| {
                r["name"].as_str().and_then(agents::agent_name) == Some(name)
                    && r["file"].as_str().is_some_and(|f| same_file(Path::new(f), file))
            })
        }
    };
    let mut check = |location: &Location, is_current: bool, recorded: bool| {
        if seen.iter().any(|(n, f)| *n == location.name && same_file(f, &location.file)) {
            return;
        }
        seen.push((location.name, location.file.clone()));
        match read_server(location) {
            Ok(Some(server)) if runs_binary(&server, binary) => {
                let owned = if location.name == "opencode" { setup::owned(&server, Path::new("")) } else { agents::owned(&server) };
                if !owned {
                    deps.manual.push((location.name, location.file.clone()));
                } else if is_current {
                    if !deps.current.contains(&location.name) {
                        deps.current.push(location.name);
                    }
                } else {
                    deps.historical.push((location.name, location.file.clone()));
                }
            }
            Err(_) if recorded => deps.unchecked.push((location.name, location.file.clone())),
            Ok(_) | Err(_) => {}
        }
    };
    for location in locations {
        check(location, true, is_recorded(location.name, &location.file));
    }
    for file in opencode_configs.iter().filter_map(Value::as_str).map(PathBuf::from) {
        check(&Location { name: "opencode", file, installed: true }, false, true);
    }
    for receipt in receipts {
        let (Some(name), Some(file)) = (receipt["name"].as_str().and_then(agents::agent_name), receipt["file"].as_str()) else { continue };
        if name != "opencode" {
            check(&Location { name, file: PathBuf::from(file), installed: true }, false, true);
        }
    }
    deps
}

/// Formats `path` for pasting into a shell command, quoting it when it contains spaces or metacharacters.
fn shell_arg_for(path: &Path, windows: bool) -> String {
    let raw = path.to_string_lossy();
    if windows {
        if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '&' | '|' | '^' | '<' | '>' | '(' | ')' | ';')) {
            return format!("\"{}\"", raw.replace('"', "\\\""));
        }
        return raw.into_owned();
    }
    let display = tilde(path);
    let body = display.strip_prefix("~/").unwrap_or(&display);
    if !body.is_empty() && body.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | ':' | '@')) {
        display
    } else {
        // Quote the full path rather than `~/...`: POSIX shells do not expand `~` inside single quotes.
        format!("'{}'", raw.replace('\'', "'\\''"))
    }
}

/// Formats an executable `path` for invocation; PowerShell requires `&` before a quoted command path.
fn shell_invoke_for(path: &Path, windows: bool) -> String {
    let arg = shell_arg_for(path, windows);
    if windows && arg.starts_with('"') { format!("& {arg}") } else { arg }
}

fn format_files(list: &[(&'static str, PathBuf)]) -> String {
    list.iter().map(|(name, file)| format!("{} ({})", agents::label(name), tilde(file))).collect::<Vec<_>>().join(", ")
}

fn kept_message(superseded: &Superseded, entry: &Path, ahead: bool, deps: &Dependents) -> String {
    let (manager, copy) = (superseded.manager, tilde(&superseded.copy));
    let tail = if superseded.updates { " and updates" } else { "" };
    let order = if ahead { " (ahead of this one on PATH)" } else { "" };
    let target = shell_arg_for(entry, cfg!(windows));
    let invoke = if ahead { shell_invoke_for(entry, cfg!(windows)) } else { "browse".to_owned() };
    let (mut reasons, mut actions) = (Vec::new(), Vec::new());
    if !deps.current.is_empty() {
        let (verb, pronoun) = if deps.current.len() == 1 { ("runs", "it") } else { ("run", "them") };
        reasons.push(format!("{} still {verb} it", names(&deps.current)));
        actions.push(format!("Run `{invoke} install --agent {}` to switch {pronoun}.", deps.current.join(" ")));
    }
    if !deps.manual.is_empty() {
        let (noun, verb) = if deps.manual.len() == 1 { ("a custom browse entry", "runs") } else { ("custom browse entries", "run") };
        let files = deps.manual.iter().map(|(_, f)| tilde(f)).collect::<Vec<_>>().join(", ");
        reasons.push(format!("{noun} in {} still {verb} it", format_files(&deps.manual)));
        actions.push(format!("Edit {files} manually to run {target} (install won't rewrite custom entries) before deleting {copy}."));
    }
    if !deps.historical.is_empty() {
        let (noun, verb) = if deps.historical.len() == 1 { ("config", "runs") } else { ("configs", "run") };
        let files = deps.historical.iter().map(|(_, f)| tilde(f)).collect::<Vec<_>>().join(", ");
        reasons.push(format!("earlier {noun} {} still {verb} it", format_files(&deps.historical)));
        actions.push(format!("Update {files} to run {target} (or rerun `{invoke} install` with the environment that selects each config) before deleting {copy}."));
    }
    if !deps.unchecked.is_empty() {
        let files = deps.unchecked.iter().map(|(_, f)| tilde(f)).collect::<Vec<_>>().join(", ");
        reasons.push(format!("{} couldn't be read or parsed", format_files(&deps.unchecked)));
        actions.push(format!("Fix or check {files}, then rerun `{invoke} install` to remove the old copy."));
    }
    format!("! Kept the separate browse at {copy}{order} because {}. {} Once updated, only the {manager} install runs{tail}.", reasons.join("; "), actions.join(" "))
}

/// Removes a leftover self-updating binary once a package-managed install has updated the selected agents, or keeps it
/// when another configured agent still runs it (or a recorded config can't be checked). Returns true when kept.
fn finish_superseded(superseded: &Superseded, entry: &Path, locations: &[Location], receipts: &[Value], opencode_configs: &[Value]) -> bool {
    let copy = &superseded.copy;
    if !copy.is_file() || same_file(copy, entry) || !is_browse(copy) {
        return false;
    }
    let deps = dependents(copy, locations, receipts, opencode_configs);
    if !deps.is_empty() {
        let ahead = other_browses(entry).iter().any(|(file, first)| *first && same_file(file, copy));
        println!("{}", kept_message(superseded, entry, ahead, &deps));
        return true;
    }
    let manager = superseded.manager;
    let tail = if superseded.updates { " and updates" } else { "" };
    match std::fs::remove_file(copy) {
        Ok(()) => println!("✓ Removed the separate browse at {}, so only the {manager} install runs{tail}", tilde(copy)),
        Err(error) => println!("! Couldn't remove the separate browse at {} ({error}); delete it so only the {manager} install runs.", tilde(copy)),
    }
    false
}

/// Puts browse where it stays up to date (see the module comment) and returns the command agents run, plus any
/// separate self-updating copy to clean up once the selected agents are updated.
fn place(flags: &Flags) -> anyhow::Result<(PathBuf, Option<Superseded>)> {
    let exe = relay::current_exe()?;
    let copy = bin_root().join(method::EXECUTABLE);
    place_install(method::install(), exe, &copy, flags)
}

fn place_install(install: Install, exe: PathBuf, copy: &Path, flags: &Flags) -> anyhow::Result<(PathBuf, Option<Superseded>)> {
    match install {
        Install::Binary(binary) => {
            self_updating(&binary, flags);
            Ok((binary, None))
        }
        Install::Global(global) => {
            let manager = global.manager.name();
            let shim = if cfg!(windows) && !matches!(global.manager, Manager::Pnpm { .. }) { None } else { global_shim(&global) };
            let entry = match shim {
                Some(shim) if needs_node(&shim) && browsers::on_path("node").is_none() => global.binary().unwrap_or(exe),
                Some(shim) => shim,
                None => global.binary().unwrap_or(exe),
            };
            println!("✓ browse {VERSION} is installed with {manager} ({}). {manager} keeps it up to date; nothing else is installed.", tilde(&entry));
            Ok((entry, Some(Superseded { copy: copy.to_path_buf(), manager, updates: true })))
        }
        Install::Pacman(pacman) => {
            let entry = pacman.binary;
            println!(
                "✓ browse {VERSION} is installed with pacman ({} at {}). Update it with your AUR helper (`yay -Syu {}` or `paru -Syu {}`); nothing else is installed.",
                pacman.package,
                tilde(&entry),
                pacman.package,
                pacman.package,
            );
            Ok((entry, Some(Superseded { copy: copy.to_path_buf(), manager: "pacman", updates: false })))
        }
        Install::Checkout => {
            println!("✓ Using this checkout's build ({}). It doesn't update itself: rebuild, then run install again.", exe.display());
            Ok((exe, None))
        }
        Install::Runner(_) | Install::Other => {
            let binary = copy_binary()?;
            self_updating(&binary, flags);
            Ok((binary, None))
        }
    }
}

/// A relay still running another version keeps serving agents with it; restart it on this one unless an agent is busy.
fn restart_outdated_relay() {
    let relay::Probe::Running(version) = relay::probe() else { return };
    if version.get("version").and_then(Value::as_str) == Some(VERSION) {
        return;
    }
    let running = version.get("version").and_then(Value::as_str).unwrap_or("an older version").to_owned();
    let busy = relay::extension_status(false).and_then(|s| s.get("targets").cloned()).and_then(|t| t.as_array().cloned()).is_some_and(|t| t.iter().any(|t| t["busy"] == true));
    if busy {
        println!("! The relay still runs browse {running} while an agent uses the browser; it switches once you run install again when it's idle.");
        return;
    }
    match relay::stop() {
        Ok(_) => println!("✓ Stopped the relay running browse {running}; the next agent call starts {VERSION}"),
        Err(error) => println!("! The relay still runs browse {running}: {error:#}"),
    }
}

fn names(list: &[&str]) -> String {
    list.iter().map(|n| agents::label(n)).collect::<Vec<_>>().join(", ")
}

fn record_receipt(receipts: &mut Vec<Value>, location: &Location, entry: &Path) {
    let file = std::path::absolute(&location.file).unwrap_or_else(|_| location.file.clone());
    receipts.retain(|r| {
        let same_name = r["name"].as_str().and_then(agents::agent_name) == Some(location.name);
        let same_path = r["file"].as_str().is_some_and(|f| same_file(Path::new(f), &file));
        !(same_name && same_path)
    });
    receipts.push(json!({ "name": location.name, "file": file, "entry": entry }));
}

fn configure_selected(locations: &[Location], selected: &[&'static str], entry: &Path, port: Option<u16>, receipts: &mut Vec<Value>, opencode_configs: &mut Vec<Value>) -> i32 {
    let command = [entry.to_string_lossy().into_owned(), "mcp".to_owned()];
    let mut status = 0;
    for location in locations.iter().filter(|l| selected.contains(&l.name)) {
        let label = agents::label(location.name);
        let file = tilde(&location.file);
        if location.name == "opencode" {
            let configured = match setup::configure_opencode(&location.file, entry, port) {
                Ok(McpEdit::Added) => { println!("✓ Added browse to {label} ({file})"); true }
                Ok(McpEdit::Updated) => { println!("✓ Updated browse in {label} ({file})"); true }
                Ok(McpEdit::UpToDate) => { println!("✓ {label} already has browse"); true }
                Ok(McpEdit::Conflict) => {
                    println!("! {label} already has a different server named browse in {file}; left it unchanged.");
                    status = 1;
                    false
                }
                Err(error) => {
                    println!("! Couldn't add browse to {label}: {error:#}");
                    status = 1;
                    false
                }
            };
            if configured {
                let abs = std::path::absolute(&location.file).unwrap_or_else(|_| location.file.clone());
                opencode_configs.retain(|f| !f.as_str().is_some_and(|f| same_file(Path::new(f), &abs)));
                opencode_configs.push(json!(abs));
            }
            continue;
        }
        let configured = match agents::edit(location, &command, false, port) {
            Ok(Edit::Added) => { println!("✓ Added browse to {label} ({file})"); true }
            Ok(Edit::Updated) => { println!("✓ Updated browse in {label} ({file})"); true }
            Ok(Edit::Unchanged | Edit::Removed) => { println!("✓ {label} already has browse"); true }
            Ok(Edit::Conflict) => {
                println!("! {label} already has a different server named browse in {file}; left it unchanged.");
                status = 1;
                false
            }
            Err(error) => {
                println!("! Couldn't add browse to {label}: {error:#}. Fix the file, then run `browse install --agent {}`.", location.name);
                status = 1;
                false
            }
        };
        if configured {
            record_receipt(receipts, location, entry);
        }
    }
    status
}

pub fn install(args: &[String]) -> anyhow::Result<i32> {
    let flags = parse(args)?;
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let caller = agents::calling_agent();
    if let Some(caller) = caller.filter(|_| flags.requested.is_empty() && !flags.all && !flags.none) {
        println!("{} is running this, so browse is set up for {}.", agents::label(caller), agents::label(caller));
    }
    let (entry, superseded) = place(&flags)?;
    let command = vec![entry.to_string_lossy().into_owned(), "mcp".to_owned()];
    // A pinned relay port goes in every entry, so an agent that starts the server with a bare environment still dials
    // the relay the extension is paired with.
    let port = browse_relay::port::env_port();
    restart_outdated_relay();

    let opencode = flags.opencode.clone().or_else(|| std::env::var_os("OPENCODE_BIN").map(PathBuf::from)).or_else(|| browsers::on_path("opencode"));
    let opencode_config = setup::opencode_config();
    let locations = agents::locations(&opencode_config, opencode.as_deref());
    let mut saved = setup::settings();
    let remembered: Option<Vec<&'static str>> = saved.get("selectedAgents").and_then(Value::as_array).map(|list| list.iter().filter_map(|v| v.as_str().and_then(agents::agent_name)).collect());
    let (ask, initial) = plan(&locations, &flags, tty, caller, remembered);
    let selected = if ask {
        println!();
        let choices: Vec<picker::Choice> = {
            let mut sorted: Vec<&Location> = locations.iter().collect();
            sorted.sort_by_key(|l| (l.name != "opencode", !l.installed, agents::label(l.name)));
            sorted.into_iter().map(|l| picker::Choice { name: l.name, label: agents::label(l.name), installed: l.installed }).collect()
        };
        match picker::pick(&choices, &initial)? {
            Some(selected) => {
                saved["selectedAgents"] = json!(selected);
                selected
            }
            None => {
                println!("Cancelled; nothing was set up. Run `browse install` again when you're ready.");
                return Ok(130);
            }
        }
    } else {
        initial
    };

    let mut receipts: Vec<Value> = saved.get("agents").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut opencode_configs: Vec<Value> = saved.get("opencodeConfigs").and_then(Value::as_array).cloned().unwrap_or_default();
    let status = configure_selected(&locations, &selected, &entry, port, &mut receipts, &mut opencode_configs);
    if let Some(superseded) = &superseded {
        let kept = finish_superseded(superseded, &entry, &locations, &receipts, &opencode_configs);
        warn_other_browses(&entry, kept.then_some(superseded.copy.as_path()));
    }
    if selected.is_empty() {
        let intro = if flags.none || ask { "Add browse to your agent as an MCP server (stdio):" } else { "No agent was set up: couldn't tell which agent is running this, and OpenCode isn't installed. Add browse to your agent as an MCP server (stdio):" };
        println!("\n{intro}");
        for line in agents::manual_entry(&command, port).lines() {
            println!("  {line}");
        }
        if !flags.none && !ask {
            println!("or rerun with `browse install --agent <name>` ({}).", AGENTS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", "));
        }
        println!();
    } else if !ask && flags.requested.is_empty() && !flags.all {
        let others: Vec<&str> = locations.iter().filter(|l| l.installed && !selected.contains(&l.name)).map(|l| l.name).collect();
        if !others.is_empty() {
            println!("Also found {}. To add browse there too: browse install --agent {}", names(&others), others.join(" "));
        }
    }

    saved["entry"] = json!(entry);
    saved["version"] = json!(VERSION);
    saved["method"] = json!(method::install().name());
    saved["agents"] = Value::Array(receipts);
    saved["opencodeConfigs"] = Value::Array(opencode_configs);
    if let Some(opencode) = opencode {
        saved["opencode"] = json!(opencode);
    }
    browse_core::files::write_private_json(&setup::settings_path(), &saved)?;

    let agent = !std::io::stdout().is_terminal();
    if agent && let Some(caller) = caller {
        println!("Agent: browse's tools appear in {} once it reloads its MCP servers; if they don't show up, ask the user to restart {}.", agents::label(caller), agents::label(caller));
    }
    if flags.remote {
        return Ok(status.max(remote::install(agent)?));
    }
    let firefox = flags.firefox || choose_browser(tty)?;
    let connected = if firefox {
        crate::firefox::connect(&crate::firefox::Options::default())?
    } else {
        let seconds = flags.wait_seconds.unwrap_or(if tty { 180 } else { 90 });
        setup::connect_extension(!flags.no_open, !flags.no_wait, Duration::from_secs(seconds))?
    };
    if tty && !selected.is_empty() && connected == 0 {
        match selected.as_slice() {
            [one] => println!("If {} was already running, restart it so it loads browse.", agents::label(one)),
            [rest @ .., last] => println!("If {} or {} were already running, restart them so they load browse.", names(rest), agents::label(last)),
            [] => {}
        }
    }
    Ok(status.max(connected))
}

/// With no Chromium browser that has the extension and a Firefox-family browser installed, a person at a terminal
/// picks which to connect; anyone else gets the Chrome flow and a pointer to `browse firefox`.
fn choose_browser(tty: bool) -> anyhow::Result<bool> {
    let apps = browse_relay::firefox::apps();
    if apps.is_empty() || relay::extension_status(false).is_some_and(|s| s["connected"] == true || s["pairingState"] == "paired-offline") {
        return Ok(false);
    }
    if !browsers::detect(&browsers::browsers()).is_empty() {
        return Ok(false);
    }
    let names = crate::firefox::installed_names().join(", ");
    if !tty {
        println!("{names} is installed too: `browse firefox` connects it instead of the Chrome extension.");
        return Ok(false);
    }
    print!("Connect which browser? [c]hrome-family browser with the browse extension / [f]irefox-family ({names}): ");
    std::io::Write::flush(&mut std::io::stdout())?;
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line)?;
    Ok(line.trim().to_lowercase().starts_with('f'))
}

/// `browse uninstall`: removes browse from every agent config where an install put it, stops the relay, and deletes
/// the executable this install placed and browse's files. A package manager's install is left to that manager.
pub fn uninstall(args: &[String]) -> anyhow::Result<i32> {
    if let Some(other) = args.first() {
        bail!("Unknown option {other} for uninstall. Run `browse --help`.");
    }
    let paths = relay_api::paths();
    // Only a browser that was paired (or connected through the extension) has an extension to remove.
    let paired = !browse_relay::pairing::read_browser_pairings(&paths).is_empty()
        || browse_relay::paths::read_json::<serde_json::Map<String, Value>>(&paths.browsers()).is_some_and(|known| known.keys().any(|key| !key.starts_with("driver:")));
    let mut status = crate::firefox::uninstall();
    match relay::stop() {
        Ok(true) => println!("✓ Stopped the relay"),
        Ok(false) => {}
        Err(error) => {
            println!("! {error:#}. Stop the browse relay process yourself; it keeps running until it's stopped.");
            status = 1;
        }
    }
    let saved = setup::settings();
    let mut opencode_files: Vec<PathBuf> = saved.get("opencodeConfigs").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(PathBuf::from)).collect();
    opencode_files.push(setup::opencode_config());
    opencode_files.dedup();
    for file in opencode_files {
        match setup::remove_opencode(&file) {
            Ok(true) => println!("✓ Removed browse from OpenCode ({})", tilde(&file)),
            Ok(false) => {}
            Err(error) => {
                println!("! Couldn't remove browse from {}: {error:#}", tilde(&file));
                status = 1;
            }
        }
    }
    let mut locations: Vec<Location> = agents::locations(&setup::opencode_config(), None).into_iter().filter(|l| l.name != "opencode").collect();
    for receipt in saved.get("agents").and_then(Value::as_array).into_iter().flatten() {
        let (Some(name), Some(file)) = (receipt["name"].as_str().and_then(agents::agent_name), receipt["file"].as_str()) else { continue };
        if name != "opencode" && !locations.iter().any(|l| l.file == Path::new(file)) {
            locations.push(Location { name, file: file.into(), installed: true });
        }
    }
    let placeholder = ["browse".to_owned(), "mcp".to_owned()];
    for location in &locations {
        let label = agents::label(location.name);
        match agents::edit(location, &placeholder, true, None) {
            Ok(Edit::Removed) => println!("✓ Removed browse from {label} ({})", tilde(&location.file)),
            Ok(Edit::Conflict) => println!("! {} has a server named browse that browse didn't write; left it unchanged.", tilde(&location.file)),
            Ok(_) => {}
            Err(error) => {
                println!("! Couldn't remove browse from {label}: {error:#}");
                status = 1;
            }
        }
    }
    let install = method::install();
    let binary = bin_root().join(method::EXECUTABLE);
    if binary.is_file() && (matches!(install, Install::Binary(_)) || is_browse(&binary)) {
        let removed = if cfg!(windows) {
            std::fs::rename(&binary, std::env::temp_dir().join(format!("browse-{}.exe", session::random_u64() as u32)))
        } else {
            std::fs::remove_file(&binary)
        };
        match removed {
            Ok(()) => println!("✓ Removed {}", tilde(&binary)),
            Err(error) => {
                println!("! Couldn't remove {} ({error}); delete it after this exits.", tilde(&binary));
                status = 1;
            }
        }
    }
    if let Some(file) = setup::remove_from_path(&bin_root()) {
        println!("✓ Took {} off your PATH ({file})", tilde(&bin_root()));
    }
    for dir in unique_paths(relay_api::browse_files()) {
        if dir.exists() {
            let removed = if cfg!(windows) {
                remove_dir_all_with_retry(Duration::from_secs(10), Duration::from_millis(100), || std::fs::remove_dir_all(&dir))
            } else {
                std::fs::remove_dir_all(&dir)
            };
            match removed {
                Ok(()) => println!("✓ Removed {}", tilde(&dir)),
                Err(error) => {
                    println!("! Couldn't remove all of {} ({error}); close running agents and delete what's left.", tilde(&dir));
                    status = 1;
                }
            }
        }
    }
    if let Install::Global(global) = &install {
        let words = global.manager.removal_words();
        println!("browse itself is still installed with {}: run `{words}` to remove it.", global.manager.name());
    } else if let Install::Pacman(pacman) = &install {
        println!("browse itself is still installed with pacman: run `sudo pacman -R {}` to remove it.", pacman.package);
    }
    if paired {
        println!("Remove the browse extension from your browser to finish (chrome://extensions).");
    }
    Ok(status)
}

fn unique_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = Vec::new();
    for path in paths {
        if !seen.contains(&path) {
            seen.push(path);
        }
    }
    seen
}

// ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33), ERROR_DIR_NOT_EMPTY (145):
// an exiting relay or Firefox child on Windows can briefly hold handles or pending-delete entries open.
fn is_transient_windows_remove_error(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33 | 145))
}

fn remove_dir_all_with_retry(timeout: Duration, step: Duration, mut remove: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut retried = false;
    loop {
        match remove() {
            Ok(()) => return Ok(()),
            Err(error) if retried && error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if is_transient_windows_remove_error(&error) && Instant::now() < deadline => {
                retried = true;
                std::thread::sleep(step);
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(name: &'static str, installed: bool) -> Location {
        Location { name, file: PathBuf::from("/x"), installed }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn flags() {
        let flags = parse(&args(&["-a", "claude", "codex", "--agent", "gemini-cli", "--no-wait"])).unwrap();
        assert_eq!(flags.requested, ["claude", "codex", "gemini"]);
        assert!(flags.no_wait);
        assert!(parse(&args(&["--agent"])).is_err());
        assert!(parse(&args(&["--agent", "nope"])).is_err());
        assert!(parse(&args(&["--bogus"])).is_err());
        assert!(parse(&args(&["--agent", "*"])).unwrap().all);
        assert!(parse(&args(&["--agent", "none"])).unwrap().none);
        assert_eq!(parse(&args(&["--wait-seconds", "5"])).unwrap().wait_seconds, Some(5));
        assert!(parse(&args(&["--firefox"])).unwrap().firefox);
        assert!(parse(&args(&["--firefox", "--remote"])).is_err());
        assert!(parse(&args(&["--zen"])).is_err());
    }

    #[test]
    fn plans() {
        let found = [location("opencode", true), location("claude", true), location("codex", false)];
        let none = Flags::default();
        assert_eq!(plan(&found, &none, true, None, None), (true, vec!["opencode", "claude"]));
        assert_eq!(plan(&found, &none, true, None, Some(vec!["claude"])), (true, vec!["claude"]));
        assert_eq!(plan(&found, &none, false, None, None), (false, vec!["opencode"]));
        assert_eq!(plan(&found, &none, false, Some("codex"), None), (false, vec!["codex"]));
        let yes = Flags { yes: true, ..Flags::default() };
        assert_eq!(plan(&found, &yes, false, None, None), (false, vec!["opencode", "claude"]));
        let requested = Flags { requested: vec!["codex"], ..Flags::default() };
        assert_eq!(plan(&found, &requested, true, Some("claude"), None), (false, vec!["codex"]));
        let nothing = [location("opencode", false), location("claude", false)];
        assert_eq!(plan(&nothing, &none, true, None, None), (true, vec!["opencode"]));
        assert_eq!(plan(&nothing, &none, false, None, None), (false, vec![]));
    }

    #[cfg(unix)]
    fn write_script(file: &Path, output: &str) {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        // Write from a child process so this process never holds a writable fd that another test's `fork()`
        // could inherit and turn the immediate exec into ETXTBSY on Linux.
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '#!/bin/sh\necho "%s"\n' "$1" > "$2" && chmod 755 "$2""#, "sh", output])
            .arg(file)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    fn only_browse_versions_count() {
        let dir = std::env::temp_dir().join(format!("browse-is-browse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, output: &str| {
            let file = dir.join(name);
            write_script(&file, output);
            file
        };
        // xdg-utils on Debian/Ubuntu installs /usr/bin/browse as a link to xdg-open.
        assert!(!is_browse(&script("xdg", "xdg-open 1.1.3")));
        assert!(is_browse(&script("real", "0.4.0")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pacman_install_does_not_copy_second_binary() {
        let dir = std::env::temp_dir().join(format!("browse-pacman-place-{}", crate::session::random_u64()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let usr_bin = dir.join("usr").join("bin").join(method::EXECUTABLE);
        std::fs::create_dir_all(usr_bin.parent().unwrap()).unwrap();
        std::fs::write(&usr_bin, "").unwrap();
        std::fs::create_dir_all(dir.join("var/lib/pacman/local/opencode-browse-bin-0.4.0-1")).unwrap();
        let copy = dir.join("home/.local/bin").join(method::EXECUTABLE);
        let install = Install::Pacman(method::Pacman { binary: usr_bin.clone(), package: "opencode-browse-bin".into() });
        let (entry, superseded) = place_install(install, usr_bin.clone(), &copy, &Flags::default()).unwrap();
        assert_eq!(entry, usr_bin);
        assert!(superseded.is_some());
        assert!(!copy.exists(), "pacman install must not create a second copy in ~/.local/bin");
        assert_eq!(removal_with_root(&usr_bin, &dir), "`sudo pacman -R opencode-browse-bin`");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn superseded_copy_stays_until_no_agent_runs_it() {
        let dir = std::env::temp_dir().join(format!("browse-superseded-{}", crate::session::random_u64()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let copy = dir.join("home/.local/bin/browse");
        write_script(&copy, "0.5.2");
        let npm_prefix = dir.join("home/npm");
        let npm_bin = npm_prefix.join("bin/browse");
        write_script(&npm_bin, "0.5.2");

        let locations = [
            Location { name: "opencode", file: dir.join("home/.config/opencode/opencode.json"), installed: true },
            Location { name: "claude", file: dir.join("home/.claude.json"), installed: true },
            Location { name: "cursor", file: dir.join("home/.cursor/mcp.json"), installed: true },
            Location { name: "codex", file: dir.join("home/.codex/config.toml"), installed: true },
        ];
        let old_cmd = [copy.to_string_lossy().into_owned(), "mcp".to_owned()];
        setup::configure_opencode(&locations[0].file, &copy, None).unwrap();
        agents::edit(&locations[2], &old_cmd, false, None).unwrap();
        agents::edit(&locations[3], &old_cmd, false, None).unwrap();

        let global = Global {
            package: npm_prefix.join("lib/node_modules/@opencode/browse"),
            platform: "browse-linux-x64".into(),
            manager: Manager::Npm { prefix: npm_prefix },
            launcher: method::Launcher::default(),
        };
        let (entry, superseded) = place_install(Install::Global(global), npm_bin.clone(), &copy, &Flags::default()).unwrap();
        let superseded = superseded.expect("global install tracks the superseded binary");
        assert_eq!(entry, npm_bin);
        assert!(copy.is_file(), "place_install must not remove the old binary before agents are updated");

        // `browse install -a claude` only edits Claude; OpenCode, Cursor, and Codex still run `copy`.
        let new_cmd = [entry.to_string_lossy().into_owned(), "mcp".to_owned()];
        let (_, selected) = plan(&locations, &parse(&args(&["-a", "claude"])).unwrap(), false, None, None);
        assert_eq!(selected, ["claude"]);
        agents::edit(&locations[1], &new_cmd, false, None).unwrap();
        assert_eq!(dependents(&copy, &locations, &[], &[]).current, ["opencode", "cursor", "codex"]);
        assert!(finish_superseded(&superseded, &entry, &locations, &[], &[]));
        assert!(is_browse(&copy), "old binary stays usable for agents that were not selected");

        // Updating OpenCode and Cursor still keeps `copy` while Codex runs it.
        setup::configure_opencode(&locations[0].file, &entry, None).unwrap();
        agents::edit(&locations[2], &new_cmd, false, None).unwrap();
        assert_eq!(dependents(&copy, &locations, &[], &[]).current, ["codex"]);
        assert!(finish_superseded(&superseded, &entry, &locations, &[], &[]));
        assert!(copy.is_file());

        // Once every configured agent points at the new install, the leftover copy is removed.
        agents::edit(&locations[3], &new_cmd, false, None).unwrap();
        assert!(dependents(&copy, &locations, &[], &[]).is_empty());
        assert!(!finish_superseded(&superseded, &entry, &locations, &[], &[]));
        assert!(!copy.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn superseded_copy_checks_pacman_receipts_symlinks_and_wrappers() {
        let dir = std::env::temp_dir().join(format!("browse-superseded-extra-{}", crate::session::random_u64()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let copy = dir.join("home/.local/bin/browse");
        write_script(&copy, "0.5.2");
        let usr_bin = dir.join("usr/bin/browse");
        write_script(&usr_bin, "0.5.2");
        let copy_str = copy.to_str().unwrap();

        assert!(runs_binary(&json!({ "command": copy_str, "args": ["mcp", "--tools", "plain"] }), &copy));
        let extra_flag = json!({ "command": copy_str, "args": ["mcp", "--other"] });
        assert!(runs_binary(&extra_flag, &copy), "extra mcp flags still run the binary");
        assert!(!agents::owned(&extra_flag), "dependency detection stays separate from rewrite ownership");
        assert!(runs_binary(&json!({ "cmd": copy_str, "args": ["mcp"] }), &copy));
        assert!(runs_binary(&json!({ "command": [copy_str, "mcp"] }), &copy));
        assert!(runs_binary(&json!({ "command": "rel-home/bin/browse", "args": ["mcp"] }), Path::new("rel-home/bin/browse")));
        assert!(!runs_binary(&json!({ "command": "browse", "args": ["mcp"] }), Path::new("rel-home/bin/browse")));
        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let mut rel_copy = PathBuf::new();
        for _ in cwd.components().skip(1) {
            rel_copy.push("..");
        }
        rel_copy.push(copy.strip_prefix("/").unwrap());
        assert!(rel_copy.is_relative());
        assert!(runs_binary(&json!({ "command": rel_copy.to_str().unwrap(), "args": ["mcp"] }), &copy));
        assert!(same_executable_for("/tmp/x/bin/browse", Path::new("/tmp/x/bin/browse.exe"), true));
        assert!(!same_executable_for("/tmp/x/bin/browse", Path::new("/tmp/x/bin/browse.exe"), false));
        assert!(same_executable_for("rel-home/bin/browse", Path::new("rel-home/bin/browse.exe"), true));
        assert!(!same_executable_for("browse", Path::new("browse.exe"), true));
        assert!(!runs_binary(&json!({ "command": "ssh", "args": ["studio", copy_str, "mcp"] }), &copy));
        assert!(!runs_binary(&json!({ "command": "docker", "args": ["run", "-i", "--rm", copy_str, "mcp"] }), &copy));
        assert!(!runs_binary(&json!({ "command": "env", "args": ["A=1", copy_str, "mcp"] }), &copy));
        assert!(!runs_binary(&json!({ "command": "browse", "args": ["mcp"] }), &copy));
        assert!(!runs_binary(&json!({ "command": copy_str, "args": ["status"] }), &copy));

        let link_dir = dir.join("link-bin");
        std::os::unix::fs::symlink(copy.parent().unwrap(), &link_dir).unwrap();
        let linked = link_dir.join("browse");
        assert!(runs_binary(&json!({ "command": linked.to_str().unwrap(), "args": ["mcp"] }), &copy));

        let extra_codex = Location { name: "codex", file: dir.join("alt-codex/config.toml"), installed: true };
        let extra_opencode = dir.join("alt-opencode/opencode.json");
        let old_cmd = [linked.to_string_lossy().into_owned(), "mcp".to_owned()];
        agents::edit(&extra_codex, &old_cmd, false, None).unwrap();
        setup::configure_opencode(&extra_opencode, &copy, None).unwrap();
        let receipts = [json!({ "name": "codex", "file": extra_codex.file, "entry": copy })];
        let opencode_configs = [json!(extra_opencode)];

        let install = Install::Pacman(method::Pacman { binary: usr_bin.clone(), package: "opencode-browse-bin".into() });
        let (entry, superseded) = place_install(install, usr_bin, &copy, &Flags::default()).unwrap();
        let superseded = superseded.expect("pacman install tracks the superseded binary");
        let deps = dependents(&copy, &[], &receipts, &opencode_configs);
        assert!(deps.current.is_empty());
        assert_eq!(deps.historical, vec![("opencode", extra_opencode.clone()), ("codex", extra_codex.file.clone())]);
        assert!(finish_superseded(&superseded, &entry, &[], &receipts, &opencode_configs));
        assert!(copy.is_file());

        // Stale receipts whose browse entry was removed do not keep the leftover copy around.
        setup::remove_opencode(&extra_opencode).unwrap();
        agents::edit(&extra_codex, &old_cmd, true, None).unwrap();
        assert!(!finish_superseded(&superseded, &entry, &[], &receipts, &opencode_configs));
        assert!(!copy.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn receipts_preserved_by_file_and_unreadable_recorded_configs_keep_copy() {
        let dir = std::env::temp_dir().join(format!("browse-superseded-receipts-{}", crate::session::random_u64()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let copy = dir.join("home/.local/bin/browse");
        write_script(&copy, "0.5.2");
        let entry = dir.join("my npm/bin/browse");
        write_script(&entry, "0.5.2");
        let superseded = Superseded { copy: copy.clone(), manager: "npm", updates: true };

        let old_codex = Location { name: "codex", file: dir.join("codex-a/config.toml"), installed: true };
        let new_codex = Location { name: "codex", file: dir.join("codex-b/config.toml"), installed: true };
        let opencode = Location { name: "opencode", file: dir.join("opencode/opencode.json"), installed: true };
        let unrecorded_cursor = Location { name: "cursor", file: dir.join("cursor/mcp.json"), installed: true };
        std::fs::create_dir_all(unrecorded_cursor.file.parent().unwrap()).unwrap();
        std::fs::write(&unrecorded_cursor.file, "{not json").unwrap();

        let mut receipts = Vec::new();
        let mut opencode_configs = Vec::new();
        assert_eq!(configure_selected(&[old_codex.clone(), opencode.clone()], &["codex", "opencode"], &copy, None, &mut receipts, &mut opencode_configs), 0);
        assert_eq!(receipts.len(), 1);
        assert_eq!(opencode_configs, vec![json!(opencode.file)]);

        // Relative config paths (e.g. a relative CODEX_HOME) are persisted as absolute paths.
        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let to_rel = |target: &Path| {
            let mut rel = PathBuf::new();
            for _ in cwd.components().skip(1) {
                rel.push("..");
            }
            rel.push(target.strip_prefix("/").unwrap());
            rel
        };
        let rel_codex = Location { name: "codex", file: to_rel(&old_codex.file), installed: true };
        let rel_opencode = Location { name: "opencode", file: to_rel(&opencode.file), installed: true };
        assert!(rel_codex.file.is_relative() && rel_opencode.file.is_relative());
        let (mut rel_receipts, mut rel_opencode_configs) = (Vec::new(), Vec::new());
        assert_eq!(configure_selected(&[rel_codex, rel_opencode], &["codex", "opencode"], &copy, None, &mut rel_receipts, &mut rel_opencode_configs), 0);
        let stored_codex = Path::new(rel_receipts[0]["file"].as_str().unwrap());
        let stored_opencode = Path::new(rel_opencode_configs[0].as_str().unwrap());
        assert!(stored_codex.is_absolute() && same_file(stored_codex, &old_codex.file), "{stored_codex:?}");
        assert!(stored_opencode.is_absolute() && same_file(stored_opencode, &opencode.file), "{stored_opencode:?}");

        // Selecting Codex under a different CODEX_HOME keeps the earlier receipt and leaves `copy` in place.
        assert_eq!(configure_selected(std::slice::from_ref(&new_codex), &["codex"], &entry, None, &mut receipts, &mut opencode_configs), 0);
        assert_eq!(receipts.len(), 2);
        let deps = dependents(&copy, &[new_codex.clone(), opencode.clone(), unrecorded_cursor.clone()], &receipts, &opencode_configs);
        assert_eq!(deps.current, ["opencode"]);
        assert_eq!(deps.historical, vec![("codex", old_codex.file.clone())]);
        assert!(deps.unchecked.is_empty(), "unrecorded broken config does not block cleanup");
        assert!(finish_superseded(&superseded, &entry, &[new_codex.clone(), opencode.clone()], &receipts, &opencode_configs));
        assert!(copy.is_file());

        // A conflict (unowned extra mcp flag) leaves the old receipt intact and still keeps `copy`.
        std::fs::write(&old_codex.file, format!("[mcp_servers.browse]\ncommand = {:?}\nargs = [\"mcp\", \"--other\"]\n", copy.to_str().unwrap())).unwrap();
        assert_eq!(configure_selected(std::slice::from_ref(&old_codex), &["codex"], &entry, None, &mut receipts, &mut opencode_configs), 1);
        assert_eq!(receipts.iter().find(|r| r["file"] == json!(old_codex.file)).unwrap()["entry"], json!(copy));
        let conflict_deps = dependents(&copy, std::slice::from_ref(&old_codex), &receipts, &[]);
        assert!(conflict_deps.current.is_empty());
        assert_eq!(conflict_deps.manual, vec![("codex", old_codex.file.clone())]);
        assert!(finish_superseded(&superseded, &entry, std::slice::from_ref(&old_codex), &receipts, &[]));
        assert!(copy.is_file());

        // Failed edits on unreadable/unparseable recorded configs preserve receipts and keep `copy`.
        std::fs::write(&old_codex.file, "[mcp_servers\n").unwrap();
        std::fs::write(&opencode.file, b"\xff\xfe").unwrap();
        assert_eq!(configure_selected(&[old_codex.clone(), opencode.clone()], &["codex", "opencode"], &entry, None, &mut receipts, &mut opencode_configs), 1);
        assert_eq!(receipts.len(), 2);
        assert_eq!(receipts.iter().find(|r| r["file"] == json!(old_codex.file)).unwrap()["entry"], json!(copy));
        assert_eq!(opencode_configs, vec![json!(opencode.file)]);
        let deps = dependents(&copy, &[new_codex.clone(), opencode.clone(), unrecorded_cursor.clone()], &receipts, &opencode_configs);
        assert_eq!(deps.unchecked, vec![("opencode", opencode.file.clone()), ("codex", old_codex.file.clone())]);
        assert!(finish_superseded(&superseded, &entry, &[new_codex.clone(), opencode.clone(), unrecorded_cursor.clone()], &receipts, &opencode_configs));
        assert!(copy.is_file());

        // Missing recorded files don't block cleanup, and an unrecorded broken config doesn't either.
        std::fs::remove_file(&old_codex.file).unwrap();
        std::fs::remove_file(&opencode.file).unwrap();
        assert!(!finish_superseded(&superseded, &entry, &[new_codex, opencode, unrecorded_cursor], &receipts, &opencode_configs));
        assert!(!copy.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn kept_message_quotes_paths_and_distinguishes_historical_and_unchecked() {
        assert_eq!(shell_arg_for(Path::new("/usr/bin/browse"), false), "/usr/bin/browse");
        assert_eq!(shell_arg_for(Path::new("/opt/my browse/bin/browse"), false), "'/opt/my browse/bin/browse'");
        assert_eq!(shell_arg_for(Path::new("/opt/o'b/bin/browse"), false), "'/opt/o'\\''b/bin/browse'");
        assert_eq!(shell_arg_for(Path::new(r"C:\Program Files\nodejs\browse.cmd"), true), r#""C:\Program Files\nodejs\browse.cmd""#);
        assert_eq!(shell_arg_for(Path::new(r"C:\npm\browse.cmd"), true), r"C:\npm\browse.cmd");
        assert_eq!(shell_invoke_for(Path::new(r"C:\Program Files\nodejs\browse.cmd"), true), r#"& "C:\Program Files\nodejs\browse.cmd""#);
        assert_eq!(shell_invoke_for(Path::new(r"C:\npm\browse.cmd"), true), r"C:\npm\browse.cmd");
        assert_eq!(shell_invoke_for(Path::new("/opt/my browse/bin/browse"), false), "'/opt/my browse/bin/browse'");

        let superseded = Superseded { copy: PathBuf::from("/opt/old/browse"), manager: "npm", updates: true };
        let entry = Path::new("/opt/my browse/bin/browse");
        let quoted = shell_arg_for(entry, cfg!(windows));
        let invoke = shell_invoke_for(entry, cfg!(windows));

        let current_msg = kept_message(&superseded, entry, true, &Dependents { current: vec!["codex"], ..Default::default() });
        assert!(current_msg.contains(&format!("`{invoke} install --agent codex`")), "{current_msg}");

        let manual_file = PathBuf::from("/opt/custom/config.toml");
        let manual_msg = kept_message(&superseded, entry, true, &Dependents { manual: vec![("codex", manual_file)], ..Default::default() });
        assert!(manual_msg.contains("/opt/custom/config.toml") && manual_msg.contains("manually"), "{manual_msg}");
        assert!(manual_msg.contains(&quoted), "{manual_msg}");
        assert!(!manual_msg.contains("install --agent") && !manual_msg.contains("rerun"), "{manual_msg}");

        let hist_file = PathBuf::from("/opt/alt codex/config.toml");
        let hist_msg = kept_message(&superseded, entry, true, &Dependents { historical: vec![("codex", hist_file)], ..Default::default() });
        assert!(hist_msg.contains("/opt/alt codex/config.toml"), "{hist_msg}");
        assert!(hist_msg.contains(&quoted), "{hist_msg}");
        assert!(!hist_msg.contains("install --agent codex"), "{hist_msg}");

        let bad_file = PathBuf::from("/opt/bad/config.toml");
        let bad_msg = kept_message(&superseded, entry, false, &Dependents { unchecked: vec![("codex", bad_file)], ..Default::default() });
        assert!(bad_msg.contains("/opt/bad/config.toml") && bad_msg.contains("couldn't be read or parsed"), "{bad_msg}");
        assert!(!bad_msg.contains("install --agent codex"), "{bad_msg}");
    }

    #[test]
    fn remove_dir_all_retries_transient_windows_errors() {
        for code in [5, 32, 33, 145] {
            assert!(is_transient_windows_remove_error(&io::Error::from_raw_os_error(code)), "{code}");
        }
        for code in [2, 3, 13, 87] {
            assert!(!is_transient_windows_remove_error(&io::Error::from_raw_os_error(code)), "{code}");
        }
        assert!(!is_transient_windows_remove_error(&io::Error::from(io::ErrorKind::PermissionDenied)));

        let mut attempts = 0;
        let result = remove_dir_all_with_retry(Duration::from_secs(5), Duration::from_millis(1), || {
            attempts += 1;
            match attempts {
                1 => Err(io::Error::from_raw_os_error(32)),
                2 => Err(io::Error::from_raw_os_error(145)),
                _ => Ok(()),
            }
        });
        assert!(result.is_ok());
        assert_eq!(attempts, 3);

        let mut attempts = 0;
        let err = remove_dir_all_with_retry(Duration::from_secs(5), Duration::from_secs(5), || {
            attempts += 1;
            Err(io::Error::from_raw_os_error(13))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(13));
        assert_eq!(attempts, 1);

        let mut attempts = 0;
        let err = remove_dir_all_with_retry(Duration::ZERO, Duration::from_secs(5), || {
            attempts += 1;
            Err(io::Error::from_raw_os_error(32))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(32));
        assert_eq!(attempts, 1);

        let mut attempts = 0;
        let result = remove_dir_all_with_retry(Duration::from_secs(5), Duration::from_millis(1), || {
            attempts += 1;
            if attempts == 1 { Err(io::Error::from_raw_os_error(5)) } else { Err(io::Error::from(io::ErrorKind::NotFound)) }
        });
        assert!(result.is_ok());
        assert_eq!(attempts, 2);

        let mut attempts = 0;
        let err = remove_dir_all_with_retry(Duration::from_secs(5), Duration::from_secs(5), || {
            attempts += 1;
            Err(io::Error::from(io::ErrorKind::NotFound))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn unique_paths_preserves_order() {
        let a = PathBuf::from("/tmp/a");
        let b = PathBuf::from("/tmp/b");
        assert_eq!(unique_paths([a.clone(), a.clone(), a.clone(), a.clone()]), vec![a.clone()]);
        assert_eq!(unique_paths([b.clone(), a.clone(), b.clone(), a.clone()]), vec![b, a]);
    }
}
