use std::fs::{DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::sys::{process_alive, uid};
use crate::{UserError, bail_user};

pub(super) fn shared(meta: &Metadata) -> bool {
    meta.uid() != uid() || meta.mode() & 0o022 != 0
}

pub(super) fn is_owned_private(meta: &Metadata) -> bool {
    meta.uid() == uid() && meta.mode() & 0o022 == 0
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
        bail_user!("{operation}: shared writable roots must have the sticky bit set");
    }
    Ok(())
}

pub(super) fn create_private_dir(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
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

pub(super) fn set_file_private(file: &File) -> std::io::Result<()> {
    file.set_permissions(Permissions::from_mode(0o600))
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

pub(super) fn check_open_identity(
    file: &File,
    opened: &Metadata,
    current: &Metadata,
    operation: &str,
) -> anyhow::Result<Option<PathBuf>> {
    if !opened.is_file()
        || opened.nlink() != 1
        || opened.mode() & 0o022 != 0
        || current.file_type().is_symlink()
        || opened.ino() != current.ino()
        || opened.dev() != current.dev()
        || opened.uid() != uid()
    {
        bail_user!("{operation}: file changed while opening it");
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        Ok(Some(real))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file;
        Ok(None)
    }
}

pub(super) fn secure_opened(path: &Path, operation: &str) -> anyhow::Result<File> {
    let file = open_options(false).open(path)?;
    let opened = file.metadata()?;
    let current = std::fs::symlink_metadata(path)?;
    if !opened.is_file()
        || opened.nlink() != 1
        || opened.uid() != uid()
        || current.file_type().is_symlink()
        || current.ino() != opened.ino()
        || current.dev() != opened.dev()
    {
        bail_user!("{operation}: file changed while opening it");
    }
    set_file_private(&file)?;
    Ok(file)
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

pub(super) fn private_for_paths(path: &str) -> bool {
    let Some(parent) = Path::new(path).parent() else { return false };
    std::fs::symlink_metadata(parent).map(|meta| meta.is_dir() && is_owned_private(&meta)).unwrap_or(false)
}
