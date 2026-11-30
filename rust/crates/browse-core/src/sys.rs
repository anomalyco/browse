//! Small OS primitives shared across crates: process liveness, executable PATH lookup and Unix uid.

use std::path::PathBuf;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{process_alive, uid};
#[cfg(windows)]
pub use windows::process_alive;

#[cfg(not(any(unix, windows)))]
pub fn process_alive(_pid: u32) -> bool {
    true
}

/// Finds an executable named `name` on `PATH` (trying `.exe` / `.cmd` on Windows).
pub fn on_path(name: &str) -> Option<PathBuf> {
    first_on_path(&[name])
}

/// Finds the first matching executable from `names` on `PATH`.
pub fn first_on_path(names: &[&str]) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ""] } else { &[""] };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            for ext in exts {
                let candidate = dir.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}
