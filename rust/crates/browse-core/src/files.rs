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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use crate::bail_user;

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
pub fn browse_owned() -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if let Some(home) = std::env::var_os("OPENCODE_BROWSER_HOME").filter(|value| !value.is_empty()) {
        folders.push(PathBuf::from(home));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for (variable, fallback) in
            [("XDG_CONFIG_HOME", ".config"), ("XDG_DATA_HOME", ".local/share"), ("XDG_STATE_HOME", ".local/state"), ("XDG_CACHE_HOME", ".cache")]
        {
            let base = std::env::var_os(variable).map(PathBuf::from).filter(|path| path.is_absolute());
            folders.push(base.unwrap_or_else(|| home.join(fallback)).join("browse"));
        }
    }
    for variable in ["APPDATA", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(variable).map(PathBuf::from).filter(|path| path.is_absolute()) {
            folders.push(base.join("browse"));
        }
    }
    folders.iter().map(|folder| real_target(folder)).collect()
}

fn lstat(path: &Path) -> anyhow::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn check(roots: &[PathBuf], target: &Path, operation: &str) -> anyhow::Result<PathBuf> {
    let roots = canonical_roots(roots);
    let resolved = real_target(target);
    if browse_owned().iter().any(|folder| resolved.starts_with(folder)) {
        bail_user!("{operation}: {} is inside browse's own files, which tools cannot access", target.display());
    }
    let Some(root) = root_of(&resolved, &roots).cloned() else {
        bail_user!("{operation}: {} is outside the file roots {}", target.display(), describe(&roots));
    };
    os::check_root_sticky(&root, operation)?;
    // Symlinks in the path as written; only root-owned aliases of a root or an ancestor (macOS /tmp -> /private/tmp)
    // are allowed.
    let mut spelling = target.to_path_buf();
    loop {
        if let Some(meta) = lstat(&spelling)?
            && meta.file_type().is_symlink()
        {
            let real = std::fs::canonicalize(&spelling).unwrap_or_default();
            if !os::is_root_owned(&meta) || !roots.iter().any(|root| root.starts_with(&real)) {
                bail_user!("{operation}: symlink paths are not allowed");
            }
        }
        if !spelling.pop() {
            break;
        }
    }
    let mut current = resolved.clone();
    while current.starts_with(&root) {
        if let Some(meta) = lstat(&current)? {
            if meta.file_type().is_symlink() {
                bail_user!("{operation}: symlink paths are not allowed");
            }
            if current != root && os::shared(&meta) {
                bail_user!(
                    "{operation}: file paths must use owned directories and files without group/world write access ({} is not); use a relative path for a file in the private files folder",
                    current.display()
                );
            }
            if !meta.is_dir() && (!meta.is_file() || !os::has_single_link(&meta)) {
                bail_user!("{operation}: expected a regular file with no hard links");
            }
        }
        if current == root || !current.pop() {
            break;
        }
    }
    if resolved.parent() == Some(root.as_path()) && os::shared(&std::fs::metadata(&root)?) {
        bail_user!("{operation}: use a private subdirectory (or a relative path), not a shared temporary directory");
    }
    Ok(resolved)
}

/// Checks one existing file path an agent wants to hand to a webpage via `upload`, returning its real path.
///
/// Unlike `output_path`, `check_upload` allows a regular private file directly inside a configured root (the caller
/// uses `private_for_paths` to decide whether Chrome may reopen the path directly or browse must copy its bytes).
pub fn check_upload(path: &str, roots: &[PathBuf]) -> anyhow::Result<PathBuf> {
    let target = Path::new(path);
    if path.is_empty() || !target.is_absolute() {
        anyhow::bail!("upload: use an absolute path inside the file roots {} ({INLINE_UPLOAD_HINT})", describe_upload_roots(roots));
    }
    if target.components().any(|c| matches!(c, Component::ParentDir)) {
        anyhow::bail!("upload: {path} contains `..`; use a plain absolute path");
    }
    let roots = canonical_roots(roots);
    let mut current = PathBuf::new();
    for component in target.components() {
        current.push(component);
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        if let Some(meta) = lstat(&current)?
            && meta.file_type().is_symlink()
        {
            let real = std::fs::canonicalize(&current).unwrap_or_default();
            if os::is_root_owned(&meta) && roots.iter().any(|root| root.starts_with(&real)) {
                continue;
            }
            anyhow::bail!("upload: {path} goes through a symlink; pass the real path");
        }
    }
    let real = std::fs::canonicalize(target).map_err(|error| anyhow::anyhow!("upload: {path}: {error}"))?;
    if browse_owned().iter().any(|folder| real.starts_with(folder)) {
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
    let mut folder = real.parent().map(Path::to_path_buf);
    while let Some(dir) = folder {
        if !dir.starts_with(root) || &dir == root {
            break;
        }
        let dir_meta = std::fs::metadata(&dir)?;
        if !os::is_owned_private(&dir_meta) {
            anyhow::bail!("upload: {} must be owned by you and not group/world-writable", dir.display());
        }
        folder = dir.parent().map(Path::to_path_buf);
    }
    if !os::is_owned_private(&meta) {
        anyhow::bail!("upload: {path} must be owned by you and not group/world-writable");
    }
    Ok(real)
}

/// Whether the folder holding an upload path is private enough for Chrome to reopen the file later.
pub fn private_for_paths(path: &str) -> bool {
    os::private_for_paths(path)
}

static FILES_DIRECTORIES: LazyLock<Mutex<HashMap<PathBuf, PathBuf>>> = LazyLock::new(Mutex::default);

fn random_suffix() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
    let mut seed = (nanos ^ (std::process::id() as u64).rotate_left(32) ^ COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1;
    (0..6)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ALPHABET[(seed % ALPHABET.len() as u64) as usize] as char
        })
        .collect()
}

/// This process's private folder for relative paths inside `base`, made 0700 on first use.
fn files_directory(base: &Path) -> anyhow::Result<PathBuf> {
    let mut directories = FILES_DIRECTORIES.lock().unwrap();
    if let Some(directory) = directories.get(base) {
        let meta = std::fs::symlink_metadata(directory)?;
        if meta.is_dir() && !meta.file_type().is_symlink() && os::is_private_dir_mode(&meta) {
            return Ok(directory.clone());
        }
        bail_user!("the private files folder {} must be an owned 0700 directory, not a symlink", directory.display());
    }
    os::prune_stale(base, FILES_DIRECTORY_PREFIX);
    for _ in 0..16 {
        let directory = base.join(format!("{FILES_DIRECTORY_PREFIX}{}-{}", std::process::id(), random_suffix()));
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

/// `raw` as an absolute, lexically normalized path; relative paths go to the first root or its private files folder.
fn absolute(roots: &[PathBuf], raw: &str, operation: &str) -> anyhow::Result<PathBuf> {
    if raw.is_empty() {
        bail_user!("{operation}: file paths must be non-empty strings");
    }
    let raw = Path::new(raw);
    if raw.is_absolute() {
        return normalize(raw);
    }
    let Some(first) = canonical_roots(roots).into_iter().next() else {
        bail_user!("{operation}: no file roots are configured (add some with {FILE_ROOTS_VARIABLE})")
    };
    let base = if os::shared(&std::fs::metadata(&first)?) { files_directory(&first)? } else { first };
    normalize(&base.join(raw))
}

/// A file path to write, checked; nothing is created yet. Directories and roots are refused.
pub fn output_path(roots: &[PathBuf], raw: &str, operation: &str) -> anyhow::Result<PathBuf> {
    let path = absolute(roots, raw, operation)?;
    let resolved = check(roots, &path, operation)?;
    if canonical_roots(roots).contains(&resolved) {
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
    check(roots, path, operation)?;
    let roots_real = canonical_roots(roots);
    let Some(directory) = path.parent() else { bail_user!("{}", output_directory_error(path)) };
    let Some(root) = root_of(directory, &roots_real).cloned() else { bail_user!("{}", output_directory_error(directory)) };
    let mut missing = Vec::new();
    let mut current = directory.to_path_buf();
    loop {
        match lstat(&current)? {
            Some(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() || (current != root && os::shared(&meta)) {
                    bail_user!("{}", output_directory_error(&current));
                }
            }
            None if current == root => bail_user!("{}", output_directory_error(&current)),
            None => missing.push(current.clone()),
        }
        if current == root || !current.pop() {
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
    if let Err(error) = check(roots, path, operation) {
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

/// Checks an open file against its path: same inode, regular file with one link, owned and not shared.
fn check_open(roots: &[PathBuf], file: &File, path: &Path, operation: &str) -> anyhow::Result<()> {
    let opened = file.metadata()?;
    let current = std::fs::symlink_metadata(path)?;
    if let Some(real) = os::check_open_identity(file, &opened, &current, operation)? {
        check(roots, &real, operation)?;
    }
    Ok(())
}

/// Reads an existing file inside the roots, at most `max` bytes.
pub fn read(roots: &[PathBuf], raw: &str, operation: &str, max: usize) -> anyhow::Result<Vec<u8>> {
    let path = absolute(roots, raw, operation)?;
    let resolved = check(roots, &path, operation)?;
    match std::fs::symlink_metadata(&resolved) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => bail_user!("{operation}: {} is not a regular file", path.display()),
        Err(_) => bail_user!("{operation}: {} does not exist", path.display()),
    }
    let file = os::open_options(false).open(&resolved)?;
    check_open(roots, &file, &resolved, operation)?;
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
    // Default ACLs can widen the mode create gave it.
    os::set_file_private(&file)?;
    if let Err(error) = check_open(roots, &file, path, operation) {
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

/// Makes a file another program wrote (ffmpeg) private: opened with O_NOFOLLOW, checked against its path, then
/// chmod 0600 through the descriptor.
pub fn secure(roots: &[PathBuf], path: &Path, operation: &str) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let file = os::secure_opened(path, operation)?;
        check_open(roots, &file, path, operation)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = (roots, path, operation);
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
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().subsec_nanos();
    let name = path.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default();
    path.with_file_name(format!(".{name}.partial-{}-{nanos:x}-{}.{extension}", std::process::id(), random_suffix()))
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
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        FILES_DIRECTORIES.lock().unwrap().remove(&root);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn upload_refuses_browse_owned_files() {
        let root = temp_root("upload-owned");
        let browse_dir = root.join("browse-home");
        std::fs::create_dir_all(&browse_dir).unwrap();
        let token = browse_dir.join("relay-token");
        std::fs::write(&token, "secret").unwrap();
        let prior = std::env::var_os("OPENCODE_BROWSER_HOME");
        // SAFETY: isolated to this test's unique temp folder name; restored immediately below.
        unsafe { std::env::set_var("OPENCODE_BROWSER_HOME", &browse_dir) };
        let result = check_upload(token.to_str().unwrap(), std::slice::from_ref(&root));
        match prior {
            Some(value) => unsafe { std::env::set_var("OPENCODE_BROWSER_HOME", value) },
            None => unsafe { std::env::remove_var("OPENCODE_BROWSER_HOME") },
        }
        let error = result.unwrap_err().to_string();
        assert!(error.contains("browse's own files"), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }
}
