//! Chrome-family browsers on this computer, which profiles have the browse extension, and opening pages in them
//! (cli/src/setup/browsers.ts).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::setup::home;

pub const STORE_ID: &str = browse_core::protocol_gen::PUBLIC_STORE_ID;

pub fn store_id() -> String {
    std::env::var("OPENCODE_BROWSER_STORE_ID")
        .ok()
        .filter(|id| id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)))
        .unwrap_or_else(|| STORE_ID.into())
}

pub fn store_url() -> String {
    format!("https://chromewebstore.google.com/detail/{}", store_id())
}

pub struct Browser {
    pub name: &'static str,
    user_data: PathBuf,
    /// macOS: the app bundle name. Elsewhere: executable names on PATH, or full paths on Windows.
    launch: Vec<String>,
}

pub struct Match {
    pub browser: usize,
    pub profile: String,
    pub profile_name: String,
    pub enabled: bool,
}

pub fn browsers() -> Vec<Browser> {
    let home = home();
    if cfg!(target_os = "macos") {
        let support = home.join("Library/Application Support");
        return [
            ("Google Chrome", "Google Chrome", "Google/Chrome"),
            ("Google Chrome Beta", "Google Chrome Beta", "Google/Chrome Beta"),
            ("Google Chrome Canary", "Google Chrome Canary", "Google/Chrome Canary"),
            ("Chromium", "Chromium", "Chromium"),
            ("Microsoft Edge", "Microsoft Edge", "Microsoft Edge"),
            ("Brave", "Brave Browser", "BraveSoftware/Brave-Browser"),
            ("Opera", "Opera", "com.operasoftware.Opera"),
            ("Vivaldi", "Vivaldi", "Vivaldi"),
            ("Helium", "Helium", "net.imput.helium"),
            ("Arc", "Arc", "Arc/User Data"),
            ("Dia", "Dia", "Dia/User Data"),
            ("Comet", "Comet", "Comet"),
        ]
        .into_iter()
        .map(|(name, app, dir)| Browser { name, user_data: support.join(dir), launch: vec![app.into()] })
        .collect();
    }
    if cfg!(windows) {
        let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let local = env("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local"));
        let roaming = env("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"));
        let programs: Vec<PathBuf> = [env("ProgramFiles"), env("ProgramFiles(x86)"), Some(local.clone())].into_iter().flatten().collect();
        let installs = |exe: &str| programs.iter().map(|dir| dir.join(exe).to_string_lossy().into_owned()).collect();
        return vec![
            Browser { name: "Google Chrome", user_data: local.join("Google/Chrome/User Data"), launch: installs("Google\\Chrome\\Application\\chrome.exe") },
            Browser { name: "Microsoft Edge", user_data: local.join("Microsoft/Edge/User Data"), launch: installs("Microsoft\\Edge\\Application\\msedge.exe") },
            Browser { name: "Brave", user_data: local.join("BraveSoftware/Brave-Browser/User Data"), launch: installs("BraveSoftware\\Brave-Browser\\Application\\brave.exe") },
            Browser { name: "Opera", user_data: roaming.join("Opera Software/Opera Stable"), launch: installs("Programs\\Opera\\opera.exe") },
            Browser { name: "Vivaldi", user_data: local.join("Vivaldi/User Data"), launch: installs("Vivaldi\\Application\\vivaldi.exe") },
            Browser { name: "Helium", user_data: local.join("imput/Helium/User Data"), launch: installs("imput\\Helium\\Application\\chrome.exe") },
        ];
    }
    let config = crate::setup::config_home();
    let chrome = std::env::var_os("CHROME_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| config.clone());
    [
        ("Google Chrome", &chrome, "google-chrome", &["google-chrome", "google-chrome-stable"][..]),
        ("Google Chrome Beta", &chrome, "google-chrome-beta", &["google-chrome-beta"]),
        ("Google Chrome Unstable", &chrome, "google-chrome-unstable", &["google-chrome-unstable"]),
        ("Chromium", &chrome, "chromium", &["chromium", "chromium-browser"]),
        ("Microsoft Edge", &config, "microsoft-edge", &["microsoft-edge", "microsoft-edge-stable"]),
        ("Brave", &config, "BraveSoftware/Brave-Browser", &["brave-browser", "brave"]),
        ("Opera", &config, "opera", &["opera"]),
        ("Vivaldi", &config, "vivaldi", &["vivaldi", "vivaldi-stable"]),
        ("Helium", &config, "net.imput.helium", &["helium", "helium-browser"]),
    ]
    .into_iter()
    .map(|(name, root, dir, exes)| Browser { name, user_data: root.join(dir), launch: exes.iter().map(|e| (*e).into()).collect() })
    .collect()
}

fn read_json(file: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Every profile, in every browser here, that has the store extension.
pub fn detect(browsers: &[Browser]) -> Vec<Match> {
    let id = store_id();
    let mut found = Vec::new();
    for (index, browser) in browsers.iter().enumerate() {
        let Some(state) = read_json(&browser.user_data.join("Local State")) else { continue };
        let profiles: Vec<(String, String)> = match state.pointer("/profile/info_cache").and_then(Value::as_object) {
            Some(cache) if !cache.is_empty() => cache
                .iter()
                .map(|(dir, info)| (dir.clone(), info.get("name").and_then(Value::as_str).unwrap_or(dir).to_owned()))
                .collect(),
            _ => vec![("Default".into(), "Default".into())],
        };
        for (dir, name) in profiles {
            let setting = ["Secure Preferences", "Preferences"]
                .iter()
                .filter_map(|file| read_json(&browser.user_data.join(&dir).join(file)))
                .find_map(|prefs| prefs.pointer(&format!("/extensions/settings/{id}")).cloned());
            let Some(setting) = setting else { continue };
            let enabled = match setting.get("disable_reasons") {
                Some(Value::Array(reasons)) => reasons.is_empty(),
                Some(Value::Number(n)) => n.as_u64() == Some(0),
                _ => true,
            };
            found.push(Match { browser: index, profile: dir, profile_name: name, enabled });
        }
    }
    found
}

/// The browsers here with a profile that has the extension enabled, for the relay to tell whether a hello saying
/// "Chrome" came from Helium (which says it is Chrome).
pub fn with_extension() -> Vec<String> {
    let all = browsers();
    let mut names: Vec<String> = detect(&all).into_iter().filter(|m| m.enabled).map(|m| all[m.browser].name.to_string()).collect();
    names.dedup();
    names
}

/// The name of the profile, in a browser here, whose browse extension holds `key` (the `profileId` it sends the relay),
/// as the browser shows it: "Work", or the account's name for a profile still called "Person 1". The extension keeps
/// the key in its own storage, which Chromium writes to `<profile>/Local Extension Settings/<extension id>/`. The store
/// extension's storage is searched first, then that of extensions loaded unpacked.
pub fn profile_name(key: &str) -> Option<String> {
    profile_name_in(&browsers().into_iter().map(|b| b.user_data).collect::<Vec<_>>(), &store_id(), key)
}

fn profile_name_in(roots: &[PathBuf], store: &str, key: &str) -> Option<String> {
    // A random id: anything short or odd could match by chance.
    if key.len() < 16 || key.len() > 128 || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    let profiles: Vec<(PathBuf, Value)> = roots
        .iter()
        .filter_map(|root| Some((root, read_json(&root.join("Local State"))?)))
        .flat_map(|(root, state)| match state.pointer("/profile/info_cache").and_then(Value::as_object) {
            Some(cache) => cache.iter().map(|(dir, info)| (root.join(dir), info.clone())).collect(),
            None => Vec::new(),
        })
        .collect();
    let holds = |profile: &Path, extension: &str| storage_holds(&profile.join("Local Extension Settings").join(extension), key.as_bytes());
    let (_, info) = profiles
        .iter()
        .find(|(profile, _)| holds(profile, store))
        .or_else(|| profiles.iter().find(|(profile, _)| unpacked_extensions(profile).iter().any(|id| holds(profile, id))))?;
    shown_name(info)
}

/// The ids of the extensions loaded unpacked in a profile.
fn unpacked_extensions(profile: &Path) -> Vec<String> {
    const UNPACKED: u64 = 4;
    let mut ids: Vec<String> = ["Secure Preferences", "Preferences"]
        .iter()
        .filter_map(|file| read_json(&profile.join(file)))
        .filter_map(|prefs| prefs.pointer("/extensions/settings").and_then(Value::as_object).cloned())
        .flat_map(|settings| settings.into_iter().filter(|(_, s)| s.get("location").and_then(Value::as_u64) == Some(UNPACKED)).map(|(id, _)| id))
        .filter(|id| id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)))
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Whether an extension's storage folder (LevelDB) has `needle` in one of its files.
fn storage_holds(folder: &Path, needle: &[u8]) -> bool {
    const MAX_FILE: u64 = 8 << 20;
    let Ok(entries) = std::fs::read_dir(folder) else { return false };
    entries.flatten().any(|entry| {
        let path = entry.path();
        let data = matches!(path.extension().and_then(|e| e.to_str()), Some("log" | "ldb"));
        data && entry.metadata().is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE)
            && std::fs::read(&path).is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
    })
}

/// A profile's name as the browser shows it: its own, or the account's name while it still has a default one.
fn shown_name(info: &Value) -> Option<String> {
    let text = |key: &str| info.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let default = info.get("is_using_default_name").and_then(Value::as_bool) == Some(true);
    default.then(|| text("gaia_name").or_else(|| text("gaia_given_name"))).flatten().or_else(|| text("name")).map(str::to_string)
}

pub use browse_core::sys::on_path;

fn spawn(program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> bool {
    Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok()
}

/// Opens `url` in a specific browser (and profile); chrome-extension:// URLs only open this way.
pub fn open_in(browser: &Browser, url: &str, profile: Option<&str>) -> bool {
    let flag = profile.map(|p| format!("--profile-directory={p}"));
    let mut args: Vec<&str> = flag.iter().map(String::as_str).collect();
    args.push(url);
    if cfg!(target_os = "macos") {
        let app = &browser.launch[0];
        let bundle = [PathBuf::from("/Applications"), home().join("Applications")]
            .into_iter()
            .map(|dir| dir.join(format!("{app}.app/Contents/MacOS/{app}")))
            .find(|exe| exe.is_file());
        return match bundle {
            Some(exe) => spawn(exe, &args),
            None => url.starts_with("http") && Command::new("open").args(["-a", app, url]).status().is_ok_and(|s| s.success()),
        };
    }
    let exe = if cfg!(windows) {
        browser.launch.iter().map(PathBuf::from).find(|p| p.is_file())
    } else {
        browser.launch.iter().find_map(|name| on_path(name))
    };
    match exe {
        Some(exe) => spawn(exe, &args),
        None => url.starts_with("http") && open_default(url),
    }
}

pub fn open_default(url: &str) -> bool {
    if cfg!(target_os = "macos") {
        Command::new("open").arg(url).status().is_ok_and(|s| s.success())
    } else if cfg!(windows) {
        Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).status().is_ok_and(|s| s.success())
    } else {
        Command::new("xdg-open").arg(url).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORE: &str = "mfnicocicmmlkpjnaffgihfjhdgjkdjg";
    const UNPACKED: &str = "abcdefghijklmnopabcdefghijklmnop";

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn a_profile_is_found_by_the_key_its_extension_stores() {
        let root = std::env::temp_dir().join(format!("browse-profile-name-{}", browse_core::rand::random_hex(6)));
        let state = serde_json::json!({ "profile": { "info_cache": {
            "Default": { "name": "Person 1", "is_using_default_name": true, "gaia_name": "Ada Lovelace" },
            "Profile 1": { "name": "Work", "is_using_default_name": false, "gaia_name": "Ada Lovelace" },
            "Profile 2": { "name": "Client", "is_using_default_name": false },
            "Profile 3": { "name": "Person 3", "is_using_default_name": true },
        } } });
        write(&root.join("Local State"), state.to_string().as_bytes());
        let storage = |profile: &str, extension: &str| root.join(profile).join("Local Extension Settings").join(extension).join("000003.log");
        let record = |id: &str| format!("\u{1}agentRelayProfile{{\"id\":\"{id}\"}}").into_bytes();
        write(&storage("Default", STORE), &record("11111111-1111-4111-8111-111111111111"));
        write(&storage("Profile 1", STORE), &record("22222222-2222-4222-8222-222222222222"));
        write(&storage("Profile 3", STORE), &record("44444444-4444-4444-8444-444444444444"));
        // An unpacked build: found only through the profile's list of unpacked extensions.
        write(&storage("Profile 2", UNPACKED), &record("33333333-3333-4333-8333-333333333333"));
        let prefs = serde_json::json!({ "extensions": { "settings": { UNPACKED: { "location": 4 } } } });
        write(&root.join("Profile 2").join("Preferences"), prefs.to_string().as_bytes());

        let roots = [root.join("missing"), root.clone()];
        let name = |key: &str| profile_name_in(&roots, STORE, key);
        assert_eq!(name("22222222-2222-4222-8222-222222222222").as_deref(), Some("Work"));
        assert_eq!(name("11111111-1111-4111-8111-111111111111").as_deref(), Some("Ada Lovelace"), "a default name shows the account's");
        assert_eq!(name("44444444-4444-4444-8444-444444444444").as_deref(), Some("Person 3"), "no account");
        assert_eq!(name("33333333-3333-4333-8333-333333333333").as_deref(), Some("Client"));
        assert_eq!(name("55555555-5555-4555-8555-555555555555"), None);
        assert_eq!(name("1111"), None, "too short to be a key");
        let _ = std::fs::remove_dir_all(&root);
    }
}
