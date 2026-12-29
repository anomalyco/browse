//! Single source of truth for file-root access rules across `browse-capture`, `browse-script`, and `browse-page`.
//!
//! Paths stay inside `ToolContext::file_roots` and outside browse's own folders, with no symlinks on the way,
//! owned private directories below the root, no hard-linked files, and nothing written directly into a shared
//! temporary folder. Files are opened with O_NOFOLLOW and checked again once open; written files go through a 0600
//! temporary file renamed into place, and folders browse creates are 0700.

#[cfg(unix)]
#[path = "files/unix.rs"]
mod os;
#[cfg(not(unix))]
#[path = "files/windows.rs"]
mod os;

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, RwLock};

use crate::bail_user;
pub use os::{create_private_dir, ensure_private_dir};

/// The user's home directory (`USERPROFILE` then `HOME` on Windows; `HOME` then `USERPROFILE` on Unix).
pub fn home_dir() -> Option<PathBuf> {
    let vars = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    vars.into_iter()
        .find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute()))
}

/// Writes `bytes` atomically to `path` (0600 temp file created with `create_new`, synced, and renamed into place),
/// ensuring the parent folder exists as 0700 on Unix.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    let temporary = partial_path(path, "tmp");
    let result = (|| {
        let mut file = os::open_options(true).open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        os::sync_parent(path);
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Writes `value` as pretty JSON atomically (0600 temp file and rename).
pub fn write_private_json<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    text.push('\n');
    write_private(path, text.as_bytes())
}

pub const FILE_ROOTS_VARIABLE: &str = "OPENCODE_BROWSER_FILE_ROOTS";
const FILES_DIRECTORY_PREFIX: &str = "opencode-browser-files-";
const INLINE_UPLOAD_HINT: &str = "files not on this machine can be passed inline as { name, data } with base64 data";

fn describe(roots: &[PathBuf]) -> String {
    let list = roots.iter().map(|root| root.display().to_string()).collect::<Vec<_>>().join(", ");
    format!("{list} (add more with {FILE_ROOTS_VARIABLE})")
}

fn describe_upload_roots(roots: &[PathBuf]) -> String {
    if roots.is_empty() {
        return "(none configured)".into();
    }
    roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")
}

fn canonical_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for root in roots {
        let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if !out.contains(&real) {
            out.push(real);
        }
    }
    out
}

/// `path` lexically normalized, refusing `..` that climbs above the filesystem root.
fn normalize(path: &Path) -> anyhow::Result<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                if !normalized.pop() {
                    bail_user!("{} climbs above the filesystem root", path.display());
                }
            }
            Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    Ok(normalized)
}

/// The real location `path` refers to: its nearest existing ancestor resolved, plus the parts that don't exist yet.
fn real_target(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&current) {
            let mut result = real;
            for part in rest.iter().rev() {
                result.push(part);
            }
            return result;
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                current = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn root_of<'a>(real: &Path, roots: &'a [PathBuf]) -> Option<&'a PathBuf> {
    roots.iter().filter(|root| real.starts_with(root)).max_by_key(|root| root.as_os_str().len())
}

/// browse's own folders (relay tokens, pairing secrets, registry, cache), whose contents tools never read or write.
fn browse_owned() -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if let Some(home) = std::env::var_os("OPENCODE_BROWSER_HOME").filter(|value| !value.is_empty()) {
        folders.push(PathBuf::from(home));
    }
    let home = home_dir();
    for (variable, fallback) in
        [("XDG_CONFIG_HOME", ".config"), ("XDG_DATA_HOME", ".local/share"), ("XDG_STATE_HOME", ".local/state"), ("XDG_CACHE_HOME", ".cache")]
    {
        let base = std::env::var_os(variable).map(PathBuf::from).filter(|path| path.is_absolute());
        if let Some(dir) = base.or_else(|| home.as_ref().map(|h| h.join(fallback))) {
            folders.push(dir.join("browse"));
        }
    }
    for variable in ["APPDATA", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(variable).map(PathBuf::from).filter(|path| path.is_absolute()) {
            folders.push(base.join("browse"));
        }
    }
    folders.iter().map(|folder| real_target(folder)).collect()
}

fn is_browse_owned(real: &Path, owned: &[PathBuf]) -> bool {
    owned.iter().any(|folder| real.starts_with(folder))
}

fn lstat(path: &Path) -> anyhow::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether `target` passes through any symlink other than a root-owned alias of a root or its ancestor (macOS
/// `/tmp -> /private/tmp`). Skips bare drive prefixes and root dirs so Windows `C:` isn't stat'd directly.
fn has_non_system_symlink(target: &Path, roots: &[PathBuf]) -> anyhow::Result<bool> {
    for ancestor in target.ancestors() {
        if ancestor.as_os_str().is_empty()
            || matches!(ancestor.components().next_back(), Some(Component::Prefix(_) | Component::RootDir))
        {
            continue;
        }
        if let Some(meta) = lstat(ancestor)?
            && meta.file_type().is_symlink()
        {
            let real = std::fs::canonicalize(ancestor).unwrap_or_default();
            if !os::is_root_owned(&meta) || !roots.iter().any(|root| root.starts_with(&real)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn check_canonical(roots: &[PathBuf], target: &Path, operation: &str, allow_shared_leaf: bool) -> anyhow::Result<PathBuf> {
    let resolved = real_target(target);
    if is_browse_owned(&resolved, &browse_owned()) {
        bail_user!("{operation}: {} is inside browse's own files, which tools cannot access", target.display());
    }
    let Some(root) = root_of(&resolved, roots).cloned() else {
        bail_user!("{operation}: {} is outside the file roots {}", target.display(), describe(roots));
    };
    os::check_root_sticky(&root, operation)?;
    if has_non_system_symlink(target, roots)? {
        bail_user!("{operation}: symlink paths are not allowed");
    }
    for current in resolved.ancestors() {
        if !current.starts_with(&root) {
            break;
        }
        if let Some(meta) = lstat(current)? {
            if meta.file_type().is_symlink() {
                bail_user!("{operation}: symlink paths are not allowed");
            }
            if current != root && !(allow_shared_leaf && current == resolved) && os::shared(&meta) {
                bail_user!(
                    "{operation}: file paths must use owned directories and files without group/world write access ({} is not; `chmod go-w {}` fixes that if it is yours); use a relative path for a file in the private files folder",
                    current.display(),
                    current.display()
                );
            }
            if !meta.is_dir() && (!meta.is_file() || !os::has_single_link(&meta)) {
                bail_user!("{operation}: expected a regular file with no hard links");
            }
        }
        if current == root {
            break;
        }
    }
    if resolved.parent() == Some(root.as_path()) && os::shared(&std::fs::metadata(&root)?) {
        bail_user!("{operation}: use a private subdirectory (or a relative path), not a shared temporary directory");
    }
    Ok(resolved)
}

fn check(roots: &[PathBuf], target: &Path, operation: &str) -> anyhow::Result<PathBuf> {
    check_canonical(&canonical_roots(roots), target, operation, false)
}

/// Checks one existing file path an agent wants to hand to a webpage via `upload`, returning its real path.
///
/// Unlike `output_path`, `check_upload` allows a regular private file directly inside a configured root (the caller
/// uses `private_for_paths` to decide whether Chrome may reopen the path directly or browse must copy its bytes).
pub fn check_upload(path: &str, roots: &[PathBuf]) -> anyhow::Result<PathBuf> {
    check_upload_with_owned(path, roots, &browse_owned())
}

/// Checks an upload path with [`check_upload`] and opens it without following symlinks, re-verifying the opened
/// descriptor so a file in a shared root cannot be swapped between check and read.
pub fn open_upload(path: &str, roots: &[PathBuf]) -> anyhow::Result<File> {
    let owned = browse_owned();
    let real = check_upload_with_owned(path, roots, &owned)?;
    let file = os::open_options(false).open(&real)?;
    let _ = check_upload_with_owned(path, roots, &owned)?;
    if let Some(fd_real) = os::verify_open(&file, &real, false, "upload")? {
        let Some(fd_path) = fd_real.to_str() else {
            anyhow::bail!("upload: file changed while opening it");
        };
        let _ = check_upload_with_owned(fd_path, roots, &owned)?;
    }
    Ok(file)
}

fn check_upload_with_owned(path: &str, roots: &[PathBuf], owned: &[PathBuf]) -> anyhow::Result<PathBuf> {
    let target = Path::new(path);
    if path.is_empty() || !target.is_absolute() {
        anyhow::bail!("upload: use an absolute path inside the file roots {} ({INLINE_UPLOAD_HINT})", describe_upload_roots(roots));
    }
    if target.components().any(|c| matches!(c, Component::ParentDir)) {
        anyhow::bail!("upload: {path} contains `..`; use a plain absolute path");
    }
    let roots = canonical_roots(roots);
    if has_non_system_symlink(target, &roots).map_err(|error| anyhow::anyhow!("upload: {path}: {error}"))? {
        anyhow::bail!("upload: {path} goes through a symlink; pass the real path");
    }
    let real = std::fs::canonicalize(target).map_err(|error| anyhow::anyhow!("upload: {path}: {error}"))?;
    if is_browse_owned(&real, owned) {
        anyhow::bail!("upload: {path} is inside browse's own files, which tools cannot access");
    }
    let Some(root) = root_of(&real, &roots) else {
        anyhow::bail!("upload: {path} is outside the file roots {} ({INLINE_UPLOAD_HINT})", describe_upload_roots(&roots));
    };
    if &real == root {
        anyhow::bail!("upload: {path} is a file root; use a file inside it");
    }
    let meta = std::fs::metadata(&real)?;
    if !meta.is_file() {
        anyhow::bail!("upload: {path} is not a regular file");
    }
    if !os::has_single_link(&meta) {
        anyhow::bail!("upload: {path} has hard links; copy it to a private folder first");
    }
    for dir in real.ancestors().skip(1) {
        if !dir.starts_with(root) || dir == root {
            break;
        }
        let dir_meta = std::fs::metadata(dir)?;
        if os::shared(&dir_meta) {
            anyhow::bail!("upload: {} must be owned by you and not group/world-writable", dir.display());
        }
    }
    if os::shared(&meta) {
        anyhow::bail!("upload: {path} must be owned by you and not group/world-writable");
    }
    Ok(real)
}

/// Whether the folder holding an upload path is private enough for Chrome to reopen the file later.
pub fn private_for_paths(path: &str) -> bool {
    Path::new(path)
        .parent()
        .and_then(|parent| std::fs::symlink_metadata(parent).ok())
        .is_some_and(|meta| meta.is_dir() && !os::shared(&meta))
}

static FILES_DIRECTORIES: LazyLock<RwLock<HashMap<PathBuf, PathBuf>>> = LazyLock::new(RwLock::default);

/// This process's private folder for relative paths inside `base`, made 0700 on first use.
fn files_directory(base: &Path) -> anyhow::Result<PathBuf> {
    // A cached folder is re-checked outside the lock, so concurrent file operations don't queue behind each stat.
    let cached = FILES_DIRECTORIES.read().unwrap_or_else(|p| p.into_inner()).get(base).cloned();
    if let Some(directory) = cached {
        return still_private(directory);
    }
    let mut directories = FILES_DIRECTORIES.write().unwrap_or_else(|p| p.into_inner());
    if let Some(directory) = directories.get(base).cloned() {
        drop(directories);
        return still_private(directory);
    }
    os::prune_stale(base, FILES_DIRECTORY_PREFIX);
    for _ in 0..16 {
        let directory = base.join(format!("{FILES_DIRECTORY_PREFIX}{}-{}", std::process::id(), crate::rand::random_hex(3)));
        match os::create_private_dir(&directory) {
            Ok(()) => {
                os::pin_private_directory(&directory, || output_directory_error(&directory))?;
                directories.insert(base.to_path_buf(), directory.clone());
                return Ok(directory);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    bail_user!("could not create a private files folder in {}", base.display())
}

/// `directory` if it is still an owned 0700 directory rather than a symlink.
fn still_private(directory: PathBuf) -> anyhow::Result<PathBuf> {
    let meta = std::fs::symlink_metadata(&directory)?;
    if meta.is_dir() && !meta.file_type().is_symlink() && os::is_private_dir_mode(&meta) {
        return Ok(directory);
    }
    bail_user!("the private files folder {} must be an owned 0700 directory, not a symlink", directory.display());
}

/// `raw` as an absolute, lexically normalized path; relative paths go to the first root or its private files folder.
fn absolute(roots: &[PathBuf], raw: &str, operation: &str) -> anyhow::Result<PathBuf> {
    if raw.is_empty() {
        bail_user!("{operation}: file paths must be non-empty strings");
    }
    let raw = Path::new(raw);
    if raw.is_absolute() {
        return normalize(raw);
    }
    let Some(first) = roots.first() else {
        bail_user!("{operation}: no file roots are configured (add some with {FILE_ROOTS_VARIABLE})")
    };
    let base = if os::shared(&std::fs::metadata(first)?) { files_directory(first)? } else { first.clone() };
    normalize(&base.join(raw))
}

/// A file path to write, checked; nothing is created yet. Directories and roots are refused.
pub fn output_path(roots: &[PathBuf], raw: &str, operation: &str) -> anyhow::Result<PathBuf> {
    let roots = canonical_roots(roots);
    let path = absolute(&roots, raw, operation)?;
    let resolved = check_canonical(&roots, &path, operation, false)?;
    if roots.contains(&resolved) {
        bail_user!("{operation}: {} is a file root; use a path inside it", path.display());
    }
    if resolved.is_dir() {
        bail_user!("{operation}: {} is a directory; give a file path", path.display());
    }
    Ok(resolved)
}

fn output_directory_error(directory: &Path) -> String {
    format!("file outputs must use real, owned directories without group/world write access, not {}", directory.display())
}

/// Creates the folders `path` needs as 0700, after refusing any existing component that is a symlink or shared below
/// the root. Returns the folders it created, outermost first.
pub fn prepare(roots: &[PathBuf], path: &Path, operation: &str) -> anyhow::Result<Vec<PathBuf>> {
    let roots_real = canonical_roots(roots);
    check_canonical(&roots_real, path, operation, false)?;
    let Some(directory) = path.parent() else { bail_user!("{}", output_directory_error(path)) };
    let Some(root) = root_of(directory, &roots_real).cloned() else { bail_user!("{}", output_directory_error(directory)) };
    let mut missing = Vec::new();
    for current in directory.ancestors() {
        match lstat(current)? {
            Some(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() || (current != root && os::shared(&meta)) {
                    bail_user!("{}", output_directory_error(current));
                }
            }
            None if current == root => bail_user!("{}", output_directory_error(current)),
            None => missing.push(current.to_path_buf()),
        }
        if current == root {
            break;
        }
    }
    let mut created = Vec::new();
    for step in missing.into_iter().rev() {
        match os::create_private_dir(&step) {
            Ok(()) => {
                created.push(step.clone());
                os::pin_private_directory(&step, || output_directory_error(&step))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                remove_created(&created);
                return Err(error.into());
            }
        }
        let meta = std::fs::symlink_metadata(&step)?;
        if !meta.is_dir() || meta.file_type().is_symlink() || os::shared(&meta) {
            remove_created(&created);
            bail_user!("{}", output_directory_error(&step));
        }
    }
    if let Err(error) = check_canonical(&roots_real, path, operation, false) {
        remove_created(&created);
        return Err(error);
    }
    Ok(created)
}

/// Removes folders `prepare` created, innermost first, as long as they are still empty.
pub fn remove_created(created: &[PathBuf]) {
    for folder in created.iter().rev() {
        let _ = std::fs::remove_dir(folder);
    }
}

/// Checks an open file against its path and roots: re-validates `path`, verifies inode identity, tightens to 0600
/// when `chmod_private` is set, and re-checks the real fd target on Linux.
fn check_open(roots: &[PathBuf], file: &File, path: &Path, chmod_private: bool, operation: &str) -> anyhow::Result<()> {
    let roots = canonical_roots(roots);
    check_canonical(&roots, path, operation, chmod_private)?;
    if let Some(real) = os::verify_open(file, path, chmod_private, operation)? {
        check_canonical(&roots, &real, operation, false)?;
    }
    Ok(())
}

/// Reads an existing file inside the roots, at most `max` bytes.
pub fn read(roots: &[PathBuf], raw: &str, operation: &str, max: usize) -> anyhow::Result<Vec<u8>> {
    let canonical = canonical_roots(roots);
    let path = absolute(&canonical, raw, operation)?;
    let resolved = check_canonical(&canonical, &path, operation, false)?;
    match std::fs::symlink_metadata(&resolved) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => bail_user!("{operation}: {} is not a regular file", path.display()),
        Err(_) => bail_user!("{operation}: {} does not exist", path.display()),
    }
    let file = os::open_options(false).open(&resolved)?;
    check_open(&canonical, &file, &resolved, false, operation)?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        bail_user!("{operation}: {} is larger than {} MiB", path.display(), max / (1024 * 1024));
    }
    Ok(bytes)
}

/// Creates a new 0600 file at `path` (its folders must exist), refusing anything already there.
pub fn create_new(roots: &[PathBuf], path: &Path, operation: &str) -> anyhow::Result<File> {
    let file = os::open_options(true).open(path)?;
    if let Err(error) = check_open(roots, &file, path, true, operation) {
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(file)
}

/// Writes `bytes` to `path` (from `output_path`): folders are created 0700, the data goes to a new 0600 file beside it
/// that is renamed over the target. Returns the folders it created.
pub fn write(roots: &[PathBuf], path: &Path, bytes: &[u8], operation: &str) -> anyhow::Result<Vec<PathBuf>> {
    let created = prepare(roots, path, operation)?;
    let temp = partial_path(path, "tmp");
    let result = (|| {
        let mut file = create_new(roots, &temp, operation)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        check(roots, path, operation)?;
        if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
            bail_user!("{operation}: {} is a directory; give a file path", path.display());
        }
        std::fs::rename(&temp, path)?;
        os::sync_parent(path);
        Ok(())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temp);
        remove_created(&created);
        return Err(error);
    }
    Ok(created)
}

/// Makes a file another program wrote (ffmpeg) private: opened with O_NOFOLLOW, checked against its path and roots,
/// then chmod 0600 through the verified descriptor.
fn secure(roots: &[PathBuf], path: &Path, operation: &str) -> anyhow::Result<()> {
    if cfg!(unix) {
        let file = os::open_options(false).open(path)?;
        check_open(roots, &file, path, true, operation)?;
        file.sync_all()?;
    } else {
        check(roots, path, operation)?;
    }
    Ok(())
}

/// Renames a finished partial file over `path` after checking `path` again.
pub fn commit(roots: &[PathBuf], partial: &Path, path: &Path, operation: &str) -> anyhow::Result<()> {
    secure(roots, partial, operation)?;
    check(roots, path, operation)?;
    std::fs::rename(partial, path)?;
    os::sync_parent(path);
    Ok(())
}

/// A sibling path for an in-progress artifact, renamed into place when it's done.
pub fn partial_path(path: &Path, extension: &str) -> PathBuf {
    let name = path.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default();
    path.with_file_name(format!(".{name}.partial-{}-{}.{extension}", std::process::id(), crate::rand::random_hex(6)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("browse-core-files-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::canonicalize(root).unwrap()
    }

    #[test]
    fn paths_stay_inside_roots() {
        let root = temp_root("inside");
        let roots = vec![root.clone()];
        assert_eq!(output_path(&roots, "a/b.png", "t").unwrap(), root.join("a/b.png"));
        assert!(output_path(&roots, "../escape.png", "t").is_err());
        assert!(output_path(&roots, "/etc/passwd", "t").is_err());
        assert!(output_path(&roots, &root.to_string_lossy(), "t").is_err());
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink("/tmp", &link).unwrap();
            assert!(output_path(&roots, "link/x.png", "t").is_err());
        }
        assert!(output_path(&[], "x.png", "t").is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn writes_are_private_and_refuse_unsafe_targets() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = temp_root("private");
        let roots = vec![root.clone()];
        let path = output_path(&roots, "deep/er/x.png", "t").unwrap();
        let created = write(&roots, &path, b"one", "t").unwrap();
        assert_eq!(created, vec![root.join("deep"), root.join("deep/er")]);
        assert_eq!(std::fs::metadata(root.join("deep")).unwrap().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write(&roots, &path, b"two", "t").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(read(&roots, "deep/er/x.png", "t", 10).unwrap(), b"two");
        std::fs::hard_link(&path, root.join("deep/link.png")).unwrap();
        let error = write(&roots, &path, b"x", "t").unwrap_err().to_string();
        assert!(error.contains("no hard links"), "{error}");
        assert!(read(&roots, "deep/link.png", "t", 10).is_err());
        std::fs::remove_file(root.join("deep/link.png")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        let error = read(&roots, "deep/er/x.png", "t", 10).unwrap_err().to_string();
        assert!(error.contains("group/world write"), "{error}");
        std::fs::set_permissions(root.join("deep"), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(output_path(&roots, "deep/new.png", "t").is_err());
        std::fs::set_permissions(root.join("deep"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&path, root.join("deep/sym.png")).unwrap();
        assert!(read(&roots, "deep/sym.png", "t", 10).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shared_roots_get_a_private_folder_for_relative_paths() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = temp_root("shared");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let roots = vec![root.clone()];
        let error = output_path(&roots, &root.join("x.png").to_string_lossy(), "t").unwrap_err().to_string();
        assert!(error.contains("not a shared temporary directory"), "{error}");
        let path = output_path(&roots, "x.png", "t").unwrap();
        let folder = path.parent().unwrap();
        assert!(folder.file_name().unwrap().to_string_lossy().starts_with(FILES_DIRECTORY_PREFIX), "{}", path.display());
        assert_eq!(std::fs::metadata(folder).unwrap().mode() & 0o777, 0o700);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        let error = output_path(&roots, "x.png", "t").unwrap_err().to_string();
        assert!(error.contains("sticky bit"), "{error}");
        assert!(error.contains(&root.display().to_string()) && error.contains("mode 777") && error.contains("chmod go-w"), "{error}");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o775)).unwrap();
        let error = output_path(&roots, &root.join("evidence/x.png").to_string_lossy(), "t").unwrap_err().to_string();
        assert!(error.contains(&root.display().to_string()) && error.contains("mode 775"), "{error}");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        FILES_DIRECTORIES.write().unwrap().remove(&root);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn upload_refuses_browse_owned_files() {
        let root = temp_root("upload-owned");
        let browse_dir = root.join("browse-home");
        std::fs::create_dir_all(&browse_dir).unwrap();
        let token = browse_dir.join("relay-token");
        std::fs::write(&token, "secret").unwrap();
        let error = check_upload_with_owned(token.to_str().unwrap(), std::slice::from_ref(&root), std::slice::from_ref(&browse_dir))
            .unwrap_err()
            .to_string();
        assert!(error.contains("browse's own files"), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn create_new_refuses_paths_outside_roots() {
        let root = temp_root("create-root");
        let outside = temp_root("create-outside");
        let target = outside.join("escape.tmp");
        let error = create_new(std::slice::from_ref(&root), &target, "t").unwrap_err().to_string();
        assert!(error.contains("outside the file roots"), "{error}");
        assert!(!target.exists(), "failed create_new cleans up the file");
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn commit_secures_group_writable_partial_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = temp_root("commit-umask");
        let roots = std::slice::from_ref(&root);
        let dest = output_path(roots, "video.mp4", "record").unwrap();
        let partial = partial_path(&dest, "mp4");
        std::fs::write(&partial, b"mp4bytes").unwrap();
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o664)).unwrap();
        commit(roots, &partial, &dest, "record").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"mp4bytes");
        assert_eq!(std::fs::metadata(&dest).unwrap().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn write_private_json_creates_private_parent_and_overwrites_atomically() {
        let root = temp_root("write-private");
        let file = root.join("nested").join("state.json");
        write_private_json(&file, &serde_json::json!({ "ok": 1 })).unwrap();
        write_private_json(&file, &serde_json::json!({ "ok": 2 })).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(r#""ok": 2"#) && text.ends_with('\n'), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(file.parent().unwrap()).unwrap().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
