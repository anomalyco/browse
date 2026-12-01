use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::path::{Path, PathBuf};

use crate::bail_user;

pub(super) fn shared(_meta: &Metadata) -> bool {
    false
}

pub(super) fn is_private_dir_mode(_meta: &Metadata) -> bool {
    true
}

pub(super) fn has_single_link(_meta: &Metadata) -> bool {
    true
}

pub(super) fn is_root_owned(_meta: &Metadata) -> bool {
    false
}

pub(super) fn check_root_sticky(_root: &Path, _operation: &str) -> anyhow::Result<()> {
    Ok(())
}

/// Creates a directory (0700 on Unix; standard directory on Windows).
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().create(path)
}

/// Creates `dir` (and missing parents).
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

pub(super) fn open_options(write: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    if write {
        options.write(true).create_new(true);
    } else {
        options.read(true);
    }
    options
}

pub(super) fn pin_private_directory(_directory: &Path, _error_message: impl Fn() -> String) -> anyhow::Result<()> {
    Ok(())
}

pub(super) fn verify_open(file: &File, path: &Path, _chmod_private: bool, operation: &str) -> anyhow::Result<Option<PathBuf>> {
    let opened = file.metadata()?;
    let current = std::fs::symlink_metadata(path)?;
    if !opened.is_file() || current.file_type().is_symlink() {
        bail_user!("{operation}: file changed while opening it");
    }
    Ok(None)
}

pub(super) fn sync_parent(_path: &Path) {}

pub(super) fn prune_stale(_base: &Path, _prefix: &str) {}
