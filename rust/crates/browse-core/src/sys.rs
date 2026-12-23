//! Small OS primitives shared across crates: process liveness, headless Windows spawns, executable PATH lookup, and Unix uid.

/// Win32 `CREATE_NO_WINDOW`: run a console application with an invisible console instead of opening a visible window.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

use std::path::PathBuf;

#[cfg(unix)]
pub(crate) fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Whether process `pid` is still running.
pub fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: signal 0 only probes whether the process exists.
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        if pid == 0 {
            return false;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                // Access denied means the process exists but we may not open it (e.g. an elevated or other-session
                // client seen from a medium-integrity relay), like EPERM on Unix.
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code) != 0;
            CloseHandle(handle);
            ok && code == STILL_ACTIVE as u32
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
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

/// Suppresses a visible console window for a headless console subprocess on Windows; no-op elsewhere.
pub fn no_window(command: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Suppresses a visible console window for a headless async console subprocess on Windows; no-op elsewhere.
pub fn no_window_tokio(command: &mut tokio::process::Command) -> &mut tokio::process::Command {
    no_window(command.as_std_mut());
    command
}
