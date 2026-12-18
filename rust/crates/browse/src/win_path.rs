//! The Windows user PATH (`HKCU\Environment\Path`): putting browse's bin folder on it at install and taking it off at
//! uninstall, only when browse added it. The value is read and written raw, so `%VAR%` entries stay unexpanded and the
//! value keeps its kind (`REG_EXPAND_SZ` for a new one). A marker file holds the exact entry browse appended; uninstall
//! takes out that entry and nothing else, so a folder that was on PATH before browse stays.
//!
//! The PATH edits are plain functions over a `UserPath` store, so they're tested on every platform; `Registry` is the
//! real store, through powershell.exe.

use std::path::Path;

use base64::Engine;

/// The user PATH's raw value and whether its kind is `REG_EXPAND_SZ` (otherwise `REG_SZ`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawPath {
    pub value: String,
    pub expand: bool,
}

pub trait UserPath {
    /// The raw value; an empty `REG_EXPAND_SZ` when there's none yet. `None` when it can't be read.
    fn read(&mut self) -> Option<RawPath>;
    fn write(&mut self, path: &RawPath) -> bool;
}

/// A folder as Windows compares it: `/` as `\`, no trailing separators, ASCII case folded.
fn normalize(entry: &str) -> String {
    entry.trim().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()
}

/// `%NAME%` replaced by `lookup(NAME)`; an unknown name stays as written, as Windows leaves it.
fn expand_vars(entry: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = entry;
    while let Some(start) = rest.find('%') {
        let Some(len) = rest[start + 1..].find('%') else { break };
        let name = &rest[start + 1..start + 1 + len];
        out.push_str(&rest[..start]);
        match lookup(name).filter(|_| !name.is_empty()) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + len + 2]),
        }
        rest = &rest[start + len + 2..];
    }
    out.push_str(rest);
    out
}

/// Whether a PATH entry, as written or expanded, is `dir`.
fn names_dir(entry: &str, dir: &str, lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    let dir = normalize(dir);
    !dir.is_empty() && (normalize(entry) == dir || normalize(&expand_vars(entry, lookup)) == dir)
}

/// Appends `dir` to the user PATH unless it's there (any spelling of it) and notes the entry in `marker` first, so
/// uninstall can take it out. True only when it was added.
pub fn add(store: &mut dyn UserPath, marker: &Path, dir: &str, lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    let Some(path) = store.read() else { return false };
    if path.value.split(';').any(|entry| names_dir(entry, dir, lookup)) {
        return false;
    }
    if browse_core::files::write_private(marker, dir.as_bytes()).is_err() {
        return false;
    }
    let sep = if path.value.is_empty() || path.value.ends_with(';') { "" } else { ";" };
    let updated = RawPath { value: format!("{}{sep}{dir}", path.value), expand: path.expand };
    if !store.write(&updated) {
        let _ = std::fs::remove_file(marker);
        return false;
    }
    true
}

/// Takes the entry `add` noted in `marker` off the user PATH, when the marker is for `dir`. Only that exact entry goes
/// (its last copy); the marker goes once it's off PATH. True when an entry was taken out.
pub fn remove(store: &mut dyn UserPath, marker: &Path, dir: &str) -> bool {
    let Ok(noted) = std::fs::read_to_string(marker) else { return false };
    if normalize(&noted).is_empty() || normalize(&noted) != normalize(dir) {
        return false;
    }
    let Some(path) = store.read() else { return false };
    let mut entries: Vec<&str> = path.value.split(';').collect();
    let Some(index) = entries.iter().rposition(|entry| *entry == noted) else {
        // Already gone (taken out by hand): nothing of browse's is left on PATH.
        let _ = std::fs::remove_file(marker);
        return false;
    };
    entries.remove(index);
    if !store.write(&RawPath { value: entries.join(";"), expand: path.expand }) {
        return false;
    }
    let _ = std::fs::remove_file(marker);
    true
}

/// The current process's environment, which is how Windows expands `%VAR%` in PATH for new processes.
pub fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The real user PATH, read and written through powershell.exe. Both scripts stop at the first error, so a failed
/// write exits non-zero instead of carrying on.
pub struct Registry;

fn powershell(script: &str, env: &[(&str, &str)]) -> Option<std::process::Output> {
    let mut command = std::process::Command::new("powershell.exe");
    command.args(["-NoProfile", "-NonInteractive", "-Command", script]).stdin(std::process::Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    let output = browse_core::sys::no_window(&mut command).output().ok()?;
    output.status.success().then_some(output)
}

impl UserPath for Registry {
    fn read(&mut self) -> Option<RawPath> {
        // Kind, then the value as base64 UTF-8: the console's code page would garble a non-ASCII folder.
        let script = "$ErrorActionPreference='Stop'; $k=[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment'); \
            if ($null -eq $k) { 'Missing'; exit 0 }; \
            try { $v=$k.GetValue('Path',$null,'DoNotExpandEnvironmentNames'); \
            if ($null -eq $v) { 'Missing' } else { [string]$k.GetValueKind('Path'); [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([string]$v)) } } \
            finally { $k.Close() }";
        let output = powershell(script, &[])?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines().map(str::trim);
        let expand = match lines.next()? {
            "Missing" => return Some(RawPath { value: String::new(), expand: true }),
            "ExpandString" => true,
            "String" => false,
            _ => return None,
        };
        let bytes = base64::engine::general_purpose::STANDARD.decode(lines.next().unwrap_or_default()).ok()?;
        Some(RawPath { value: String::from_utf8(bytes).ok()?, expand })
    }

    fn write(&mut self, path: &RawPath) -> bool {
        // Clearing a variable that isn't set is only there so Windows tells new terminals the environment changed.
        let script = "$ErrorActionPreference='Stop'; $k=[Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment'); \
            try { $k.SetValue('Path', [string]$env:BROWSE_PATH_VALUE, [Microsoft.Win32.RegistryValueKind]$env:BROWSE_PATH_KIND) } \
            finally { $k.Close() }; \
            try { [Environment]::SetEnvironmentVariable('BROWSE_PATH_REFRESH', $null, 'User') } catch {}";
        let kind = if path.expand { "ExpandString" } else { "String" };
        powershell(script, &[("BROWSE_PATH_VALUE", &path.value), ("BROWSE_PATH_KIND", kind)]).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const DIR: &str = r"C:\Users\me\.local\bin";

    struct Fake {
        path: Option<RawPath>,
        fail_writes: bool,
        writes: usize,
    }

    impl Fake {
        fn new(value: &str, expand: bool) -> Self {
            Self { path: Some(RawPath { value: value.into(), expand }), fail_writes: false, writes: 0 }
        }
        fn value(&self) -> &str {
            &self.path.as_ref().unwrap().value
        }
    }

    impl UserPath for Fake {
        fn read(&mut self) -> Option<RawPath> {
            self.path.clone()
        }
        fn write(&mut self, path: &RawPath) -> bool {
            if self.fail_writes {
                return false;
            }
            self.writes += 1;
            self.path = Some(path.clone());
            true
        }
    }

    fn lookup(name: &str) -> Option<String> {
        name.eq_ignore_ascii_case("USERPROFILE").then(|| r"C:\Users\me".to_owned())
    }

    fn marker(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("browse-win-path-{name}-{}", crate::session::random_u64()));
        dir.join("windows-path")
    }

    #[test]
    fn adds_a_missing_entry_and_takes_it_out_again() {
        let original = r"%USERPROFILE%\go\bin;C:\tools";
        let mut store = Fake::new(original, true);
        let marker = marker("missing");
        assert!(add(&mut store, &marker, DIR, &lookup));
        assert_eq!(store.value(), format!(r"{original};{DIR}"));
        assert!(store.path.as_ref().unwrap().expand, "keeps REG_EXPAND_SZ");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), DIR);
        assert!(remove(&mut store, &marker, DIR));
        assert_eq!(store.value(), original);
        assert!(!marker.exists());
    }

    #[test]
    fn an_empty_or_missing_path_gets_just_the_entry() {
        let mut store = Fake::new("", true);
        let marker = marker("empty");
        assert!(add(&mut store, &marker, DIR, &lookup));
        assert_eq!(store.value(), DIR);
        assert!(remove(&mut store, &marker, DIR));
        assert_eq!(store.value(), "");
    }

    #[test]
    fn a_folder_already_on_path_is_left_alone() {
        for existing in [DIR, r"c:\users\ME\.local\bin", r"C:\Users\me\.local\bin\", "C:/Users/me/.local/bin/", r"%USERPROFILE%\.local\bin", r"%userprofile%\.local\bin\"] {
            let original = format!(r"C:\tools;{existing}");
            let mut store = Fake::new(&original, true);
            let marker = marker("present");
            assert!(!add(&mut store, &marker, DIR, &lookup), "{existing}");
            assert_eq!(store.writes, 0, "{existing}");
            assert!(!marker.exists(), "{existing}");
            assert!(!remove(&mut store, &marker, DIR), "{existing}");
            assert_eq!(store.value(), original, "{existing}");
        }
    }

    #[test]
    fn repeated_setup_and_uninstall_take_out_only_browses_entry() {
        let mut store = Fake::new(r"C:\tools", false);
        let marker = marker("repeat");
        assert!(add(&mut store, &marker, DIR, &lookup));
        assert!(!add(&mut store, &marker, DIR, &lookup));
        assert_eq!(store.value(), format!(r"C:\tools;{DIR}"));
        assert!(marker.exists(), "a second setup keeps the first one's marker");
        assert!(remove(&mut store, &marker, DIR));
        assert!(!remove(&mut store, &marker, DIR));
        assert_eq!(store.value(), r"C:\tools");
        assert!(!store.path.as_ref().unwrap().expand, "keeps REG_SZ");
    }

    #[test]
    fn a_marker_for_another_folder_changes_nothing() {
        let mut store = Fake::new(&format!(r"C:\tools;{DIR}"), true);
        let marker = marker("other");
        browse_core::files::write_private(&marker, br"D:\elsewhere\bin").unwrap();
        assert!(!remove(&mut store, &marker, DIR));
        assert_eq!(store.writes, 0);
        assert!(marker.exists());
    }

    #[test]
    fn a_marker_matches_its_folder_spelled_with_forward_slashes() {
        let mut store = Fake::new(r"C:\tools", true);
        let marker = marker("slashes");
        assert!(add(&mut store, &marker, DIR, &lookup));
        assert!(remove(&mut store, &marker, "C:/Users/me/.local/bin/"));
        assert_eq!(store.value(), r"C:\tools");
    }

    #[test]
    fn failed_writes_claim_nothing_and_keep_the_marker() {
        let mut store = Fake::new(r"C:\tools", true);
        store.fail_writes = true;
        let marker = marker("fail");
        assert!(!add(&mut store, &marker, DIR, &lookup));
        assert!(!marker.exists(), "no marker without the entry");

        store.fail_writes = false;
        assert!(add(&mut store, &marker, DIR, &lookup));
        store.fail_writes = true;
        assert!(!remove(&mut store, &marker, DIR));
        assert!(marker.exists(), "the marker stays until the entry is off PATH");
        store.fail_writes = false;
        assert!(remove(&mut store, &marker, DIR));
        assert_eq!(store.value(), r"C:\tools");
    }

    #[test]
    fn an_unreadable_path_changes_nothing() {
        let mut store = Fake { path: None, fail_writes: false, writes: 0 };
        let marker = marker("unreadable");
        assert!(!add(&mut store, &marker, DIR, &lookup));
        assert!(!marker.exists());
    }

    #[test]
    fn only_the_noted_entry_goes_when_the_user_added_another_copy() {
        let mut store = Fake::new(r"C:\tools", true);
        let marker = marker("copy");
        assert!(add(&mut store, &marker, DIR, &lookup));
        store.path.as_mut().unwrap().value.push_str(r";%USERPROFILE%\.local\bin");
        assert!(remove(&mut store, &marker, DIR));
        assert_eq!(store.value(), r"C:\tools;%USERPROFILE%\.local\bin");
    }

    #[test]
    fn expands_known_variables_and_keeps_unknown_ones() {
        assert_eq!(expand_vars(r"%USERPROFILE%\bin", &lookup), r"C:\Users\me\bin");
        assert_eq!(expand_vars(r"%NOPE%\bin;50%", &lookup), r"%NOPE%\bin;50%");
    }
}
