use std::fs::{DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::sys::{process_alive, uid};
use crate::{UserError, bail_user};

pub(super) fn shared(meta: &Metadata) -> bool {
    meta.uid() != uid() || meta.mode() & 0o022 != 0
}

pub(super) fn is_private_dir_mode(meta: &Metadata) -> bool {
    meta.mode() & 0o777 == 0o700 && !shared(meta)
}

pub(super) fn has_single_link(meta: &Metadata) -> bool {
    meta.nlink() == 1
}

pub(super) fn is_root_owned(meta: &Metadata) -> bool {
    meta.uid() == 0
}

pub(super) fn check_root_sticky(root: &Path, operation: &str) -> anyhow::Result<()> {
    let meta = std::fs::metadata(root)?;
    if meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0 {
        bail_user!(
            "{operation}: the file root {} is group/world-writable (mode {:o}) without the sticky bit; run `chmod go-w {}` (or `chmod +t` for a shared folder) and try again",
            root.display(),
            meta.mode() & 0o7777,
            root.display()
        );
    }
    Ok(())
}

/// Creates a directory readable/writable only by this user (0700 on Unix).
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

/// Creates `dir` (and missing parents) and sets it readable/writable only by this user (0700 on Unix).
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, Permissions::from_mode(0o700))
}

pub(super) fn open_options(write: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    if write {
        options.write(true).create_new(true);
    } else {
        options.read(true);
    }
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options
}

pub(super) fn pin_private_directory(directory: &Path, error_message: impl Fn() -> String) -> anyhow::Result<()> {
    let refuse = || anyhow::Error::new(UserError(error_message()));
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(directory)
        .map_err(|_| refuse())?;
    let opened = file.metadata()?;
    let current = std::fs::symlink_metadata(directory)?;
    if !opened.is_dir()
        || opened.uid() != uid()
        || current.file_type().is_symlink()
        || current.dev() != opened.dev()
        || current.ino() != opened.ino()
    {
        return Err(refuse());
    }
    if opened.mode() & 0o777 != 0o700 {
        file.set_permissions(Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Checks an open file against `path` (same inode/dev, regular single-link file owned by this user), tightening it
/// to 0600 when `chmod_private` is set or verifying it isn't group/world-writable otherwise. Returns `/proc/self/fd`
/// on Linux for an additional real-path check.
pub(super) fn verify_open(file: &File, path: &Path, chmod_private: bool, operation: &str) -> anyhow::Result<Option<PathBuf>> {
    let opened = file.metadata()?;
    let current = std::fs::symlink_metadata(path)?;
    if !opened.is_file()
        || opened.nlink() != 1
        || (!chmod_private && opened.mode() & 0o022 != 0)
        || current.file_type().is_symlink()
        || opened.ino() != current.ino()
        || opened.dev() != current.dev()
        || opened.uid() != uid()
    {
        bail_user!("{operation}: file changed while opening it");
    }
    if chmod_private {
        // Default ACLs or an external writer (ffmpeg) can leave a wider mode; tighten through the verified fd.
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        Ok(Some(real))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(None)
    }
}

pub(super) fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(folder) = File::open(parent)
    {
        let _ = folder.sync_all();
    }
}

/// Removes private files folders left behind by processes that are gone.
pub(super) fn prune_stale(base: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix(prefix) else { continue };
        let Some((pid, suffix)) = rest.split_once('-') else { continue };
        let Ok(pid) = pid.parse::<u32>() else { continue };
        if suffix.len() != 6 || pid == 0 || pid == std::process::id() || process_alive(pid) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.is_dir()
            && meta.uid() == uid()
        {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}
