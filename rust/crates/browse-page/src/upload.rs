//! File upload handling: path validation / base64 inline decoding, file-chooser interception,
//! local path probing, and chunked copy into the page when the browser cannot read local paths directly.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow, bail};
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::{Engine, alphabet};
use browse_core::files::{check_upload, open_upload, private_for_paths};
use browse_core::{DriverError, FileChooser, FileChooserArm, TabDriver, TabId, ToolContext, ToolOutput};
use serde_json::{Value, json};

use crate::actions::{self, PointerOptions};
use crate::aftermath::AfterOptions;
use crate::input::Input;
use crate::page::{Arg, ElementOr, TabPage, v};
use crate::target::{self, ResolveOptions, Spec};
use crate::tools::{ACTION_TIMEOUT_MS, Ctx, open_input, run_action, target_label, timeout_arg};

/// The most bytes one upload sends into the page when it copies files in (paths the browser can read have no limit).
const MAX_UPLOAD_BYTES: u64 = 50 * 1024 * 1024;

/// Inline data may be line-wrapped and may have lost its padding on the way, so decode it as such (not URL-safe).
const INLINE_BASE64: GeneralPurpose =
    GeneralPurpose::new(&alphabet::STANDARD, GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent));

/// One entry of the upload tool's `files`: a path this machine can read, or bytes passed inline.
#[derive(Clone, Debug)]
enum UploadFile {
    Path(String),
    Inline(InlineFile),
}

/// A file an agent passed as `{ name, data }` (base64) when its bytes aren't on this machine.
#[derive(Clone, Debug)]
pub struct InlineFile {
    pub name: String,
    pub bytes: Arc<[u8]>,
    pub mime_type: Option<String>,
    pub last_modified: Option<u64>,
}

impl UploadFile {
    /// The name the page sees for this file.
    pub fn name(&self) -> String {
        match self {
            UploadFile::Path(path) => Path::new(path).file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default(),
            UploadFile::Inline(file) => file.name.clone(),
        }
    }

    /// Checks a path again (it may have changed since the call started) and returns the files to send.
    pub fn checked(&self, roots: &[PathBuf]) -> Result<UploadFile> {
        match self {
            UploadFile::Path(path) => Ok(UploadFile::Path(check_upload(path, roots)?.display().to_string())),
            inline => Ok(inline.clone()),
        }
    }
}

/// Reads the upload tool's `files` argument: a path or inline `{ name, data }` object, or an array mixing both.
fn parse_upload_files(value: Option<&Value>) -> Result<Vec<UploadFile>> {
    let entries: Vec<&Value> = match value {
        Some(value @ (Value::String(_) | Value::Object(_))) => vec![value],
        Some(Value::Array(files)) => files.iter().collect(),
        _ => bail!("upload needs files: absolute paths inside the file roots, or inline files as {{ name, data }} with base64 data"),
    };
    entries.into_iter().map(parse_upload_file).collect()
}

fn parse_upload_file(value: &Value) -> Result<UploadFile> {
    if let Some(path) = value.as_str() {
        return Ok(UploadFile::Path(path.to_string()));
    }
    let Some(object) = value.as_object() else {
        bail!("upload: each file is an absolute path or an inline {{ name, data }} object");
    };
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        bail!("upload: an inline file needs a name");
    };
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') || name.contains('\0') {
        bail!("upload: {name:?} is not a plain file name; inline files take a name, not a path");
    }
    let Some(data) = object.get("data").and_then(Value::as_str) else {
        bail!("upload: {name}: an inline file needs data as base64");
    };
    // Refuse far oversized data before copying it to strip whitespace. Base64 is mostly payload: only a string that
    // is more than half whitespace could come back under the cap, which line-wrapped base64 never is, so this refuses
    // it early without rejecting a file that would fit. The exact check after stripping stays.
    let bound = data.len() as u64 / 4 * 3;
    if bound > MAX_UPLOAD_BYTES * 2 {
        bail!("upload: {name}: too much data to decode; browse uploads at most {} MB per call", MAX_UPLOAD_BYTES / 1_048_576);
    }
    let encoded: Vec<u8> = data.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    let padding = encoded.iter().rev().take_while(|byte| **byte == b'=').count() as u64;
    let decoded = (encoded.len() as u64).saturating_sub(padding) * 3 / 4;
    if decoded > MAX_UPLOAD_BYTES {
        bail!(
            "upload: {name} is {:.1} MB; browse uploads at most {} MB per call",
            decoded as f64 / 1_048_576.0,
            MAX_UPLOAD_BYTES / 1_048_576
        );
    }
    let bytes = INLINE_BASE64.decode(&encoded).map_err(|_| anyhow::anyhow!("upload: {name}: data is not valid base64"))?;
    let mime_type = match object.get("mimeType") {
        None | Some(Value::Null) => None,
        Some(Value::String(mime)) => Some(mime.clone()),
        Some(_) => bail!("upload: {name}: mimeType must be a string"),
    };
    let last_modified = match object.get("lastModified") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64() {
            Some(milliseconds) => Some(milliseconds),
            None => bail!("upload: {name}: lastModified must be milliseconds as a number"),
        },
    };
    Ok(UploadFile::Inline(InlineFile { name: name.to_string(), bytes: bytes.into(), mime_type, last_modified }))
}

pub(crate) async fn upload(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open_input(&ctx, &args, "upload").await?;
    let spec = Spec::from_args(&args).ok_or_else(|| anyhow!("upload needs a ref or selector for the file input, or for the button that opens its file chooser"))?;
    let files = parse_upload_files(args.get("files"))?;
    let files: Vec<UploadFile> = files.iter().map(|file| file.checked(&c.ctx.file_roots)).collect::<Result<_>>()?;
    let timeout = timeout_arg(&args, ACTION_TIMEOUT_MS);
    let explicit_timeout = args.get("timeout").and_then(Value::as_u64).is_some();
    run_action(&c, AfterOptions { expect_navigation: false, ..AfterOptions::default() }, move |c, input, out| {
        Box::pin(async move {
            let resolved = target::resolve(&c.page, &c.tab_state, &spec, ResolveOptions { timeout, act: true }).await?;
            let name = if resolved.label.is_empty() { spec.label() } else { resolved.label.clone() };
            let (target, interception) = match c.page.call_element_result(&resolved.element.frame, "fileInput", vec![Arg::Element(resolved.element.clone())], true).await? {
                ElementOr::Element(element) => (element, None),
                ElementOr::Status(_) => {
                    let (target, interception) = upload_through_file_chooser(c, input, &spec, &name, timeout, explicit_timeout).await?;
                    (target, Some(interception))
                }
            };
            let human = input.human();
            let sent = set_files(c, &c.page, &target, &files, c.ctx.browser.connected_locally(c.page.tab()).await, human).await;
            if let Some(interception) = interception {
                interception.disarm().await;
            }
            let via = sent?;
            out.insert("target".into(), target_label(&spec, &resolved.label));
            out.insert("files".into(), json!(files.iter().map(UploadFile::name).collect::<Vec<_>>()));
            out.insert("via".into(), json!(via));
            Ok(())
        })
    })
    .await
}

/// Keeps native file chooser interception off after the upload, however it ends, and holds the tab's chooser
/// lock until the disable has gone out.
struct ChooserInterception {
    driver: Arc<dyn TabDriver>,
    arm: FileChooserArm,
    lock: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl ChooserInterception {
    async fn arm(page: &Arc<TabPage>, timeout: Duration) -> Result<Self> {
        let lock = tokio::time::timeout(timeout, page.file_chooser.clone().lock_owned())
            .await
            .map_err(|_| anyhow!("upload timed out waiting for the tab's file chooser"))?;
        let driver = page.driver().clone();
        let arm = driver.prepare_file_chooser_interception();
        // The guard exists before enabling, so a dropped enable still disarms this generation.
        let guard = Self { driver: driver.clone(), arm, lock: Some(lock) };
        driver.arm_file_chooser_interception(arm).await.map_err(|error| match error {
            DriverError::Unsupported(_) => anyhow!(
                r#"uploading by clicking a button that opens a file chooser is not supported by this browser; target the underlying <input type="file"> directly instead"#,
            ),
            other => crate::page::driver_error(other),
        })?;
        Ok(guard)
    }

    async fn disarm(mut self) {
        self.driver.disarm_file_chooser_interception(self.arm).await;
        // Released only after the disable finishes.
        self.lock = None;
    }
}

impl Drop for ChooserInterception {
    fn drop(&mut self) {
        let Some(lock) = self.lock.take() else { return };
        let driver = self.driver.clone();
        let arm = self.arm;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(browse_core::run_internal(async move {
                driver.disarm_file_chooser_interception(arm).await;
                drop(lock);
            }));
        }
    }
}

/// Clicks a target that opens a native file chooser and returns the input Chrome says it would fill, with
/// interception still on so the files can be set before it is turned off.
async fn upload_through_file_chooser(
    c: &Ctx,
    input: &mut Input<'_>,
    spec: &Spec,
    name: &str,
    timeout: Duration,
    explicit_timeout: bool,
) -> Result<(crate::page::Element, ChooserInterception)> {
    let (resolved, at) = actions::locate(
        &c.page,
        &c.tab_state,
        input,
        spec,
        PointerOptions { timeout, force: false, position: None, hit_test: true, enabled: true },
    )
    .await?;
    // Move first, so only the press that follows arming can open the chooser.
    input.move_to(at, 1).await?;
    let interception = ChooserInterception::arm(&c.page, timeout).await?;
    let started = Instant::now();
    let clicked = async {
        input.click_after_move("left", 1).await?;
        let remaining = timeout.saturating_sub(started.elapsed()).max(Duration::from_millis(1));
        let wait = if explicit_timeout { remaining } else { remaining.min(Duration::from_secs(2)) };
        match c.page.driver().take_file_chooser(wait).await.map_err(crate::page::driver_error)? {
            Some(FileChooser { frame, input: Some(handle) }) => {
                if frame.as_str() != resolved.element.frame {
                    bail!("the file chooser opened in a different frame than {name}");
                }
                if handle.document != resolved.element.handle.document {
                    bail!("the frame navigated before the file chooser opened");
                }
                c.page.track_transient(handle.clone());
                Ok(crate::page::Element {
                    frame: handle.frame.as_str().to_string(),
                    handle,
                })
            }
            Some(_) => bail!("the file chooser opened from {name}, but browse could not find the file input it would fill"),
            None => bail!("clicked {name}: it isn't a file input or its label, and it opened no file chooser"),
        }
    }
    .await;
    match clicked {
        Ok(target) => Ok((target, interception)),
        Err(error) => {
            interception.disarm().await;
            Err(error)
        }
    }
}

/// Raw bytes per chunk sent to the page (base64 makes each call about a third larger).
const UPLOAD_CHUNK: usize = 768 * 1024;

fn upload_status(status: Option<&str>) -> Result<()> {
    match status {
        Some("ok") => Ok(()),
        Some("not-multiple") => bail!("upload: the file input takes a single file (it has no `multiple` attribute); pass one file"),
        Some("disabled") => bail!("upload: the file input is disabled"),
        _ => bail!("upload: the page did not accept the files"),
    }
}

fn mime_type(path: &std::path::Path) -> &'static str {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match extension.as_str() {
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "md" => "text/markdown",
        _ => "",
    }
}

/// Puts files into a file input: when the browser reads this filesystem Chrome takes them from disk, else browse reads
/// them and sends the bytes, so it works when the browser is on another machine and without the extension's file URL
/// access.
async fn set_files(
    c: &Ctx,
    page: &Arc<TabPage>,
    input: &crate::page::Element,
    files: &[UploadFile],
    connected_locally: bool,
    human: bool,
) -> Result<&'static str> {
    // The target may have taken a while to resolve since the first check: check every path again, for both routes.
    let checked: Vec<UploadFile> = files.iter().map(|file| file.checked(&c.ctx.file_roots)).collect::<Result<_>>()?;
    upload_status(page.call_element(input, "uploadCheck", vec![v(checked.len())], false).await?.as_str())?;
    let paths: Option<Vec<String>> = checked
        .iter()
        .map(|file| match file {
            UploadFile::Path(path) => Some(path.clone()),
            UploadFile::Inline(_) => None,
        })
        .collect();
    if connected_locally {
        if let Some(paths) = paths
            && paths.iter().all(|path| private_for_paths(path))
        {
            if probe_paths(page, input, &paths).await? {
                let bufs: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
                page.guard_dialog(page.driver().set_files(&input.handle, &bufs)).await?;
                return Ok("paths");
            }
        } else if human
            && let Some((paths, staged)) = stage_for_paths(&checked, &c.ctx.file_roots)?
        {
            if probe_paths(page, input, &paths).await? {
                // Fetch the tab's store and check for an already-open dialog before retaining, so a pre-dispatch
                // failure drops the staged directory immediately without evicting older ones.
                let store = staged_uploads(&c.ctx, page.tab()).await?;
                page.ensure_no_dialog().await?;
                let bufs: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
                // Register as pending before dispatching set_files: browsers read File objects lazily, so the
                // directory must survive cancellation, timeouts, interrupts, or a blocking dialog, without evicting
                // older uploads if set_files is definitively refused.
                let pending = PendingRetention::new(store, staged);
                if let Err(error) = page.guard_dialog(page.driver().set_files(&input.handle, &bufs)).await {
                    if is_pre_install_failure(&error) {
                        pending.discard();
                    }
                    return Err(error);
                }
                return Ok("paths");
            }
            // Copy from the already-verified private staged snapshots instead of re-reading shared-directory paths
            // after the probe's awaits; `staged` is dropped once the copy finishes.
            let fallback: Vec<UploadFile> = checked
                .into_iter()
                .zip(paths)
                .map(|(file, staged_path)| match file {
                    UploadFile::Path(_) => UploadFile::Path(staged_path),
                    inline @ UploadFile::Inline(_) => inline,
                })
                .collect();
            let copied = set_files_by_copy(page, input, &fallback).await;
            drop(staged);
            copied?;
            return Ok("copy");
        }
    }
    set_files_by_copy(page, input, &checked).await?;
    Ok("copy")
}

/// The most staged upload directories kept alive per tab, and their combined byte cap; oldest are evicted first.
const MAX_STAGED_DIRS: usize = 64;
const MAX_STAGED_BYTES: u64 = 64 * 1024 * 1024;

/// A private temporary directory holding staged files for one upload; removed on drop.
struct StagedDir {
    dir: PathBuf,
    bytes: u64,
}

impl StagedDir {
    fn create() -> Option<Self> {
        for _ in 0..4 {
            let suffix = browse_core::rand::try_random_hex(8)?;
            let dir = std::env::temp_dir().join(format!("browse-upload-stage-{}-{suffix}", std::process::id()));
            match browse_core::files::create_private_dir(&dir) {
                Ok(()) => return Some(Self { dir, bytes: 0 }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for StagedDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Per-tab ring of staged upload directories, kept until evicted or the tab's `TabState` is dropped.
#[derive(Default)]
struct StagedUploads {
    dirs: VecDeque<StagedDir>,
    pending: Vec<StagedDir>,
    bytes: u64,
}

impl StagedUploads {
    fn take_pending(&mut self, dir: &Path) -> Option<StagedDir> {
        let pos = self.pending.iter().position(|entry| entry.dir == dir)?;
        Some(self.pending.swap_remove(pos))
    }

    fn commit(&mut self, dir: &Path) -> Vec<StagedDir> {
        let Some(entry) = self.take_pending(dir) else { return Vec::new() };
        self.retain_with_limits(entry, MAX_STAGED_DIRS, MAX_STAGED_BYTES)
    }

    fn retain_with_limits(&mut self, entry: StagedDir, max_dirs: usize, max_bytes: u64) -> Vec<StagedDir> {
        let mut evicted = Vec::new();
        while !self.dirs.is_empty()
            && (self.dirs.len() >= max_dirs || self.bytes.saturating_add(entry.bytes) > max_bytes)
        {
            if let Some(old) = self.dirs.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.bytes);
                evicted.push(old);
            }
        }
        self.bytes = self.bytes.saturating_add(entry.bytes);
        self.dirs.push_back(entry);
        evicted
    }
}

/// Registers a staged directory as pending in `TabState` before `set_files` and commits it (evicting older committed
/// entries outside the lock) on drop, unless discarded after a definitive pre-install refusal.
struct PendingRetention {
    store: Arc<Mutex<StagedUploads>>,
    dir: Option<PathBuf>,
}

impl PendingRetention {
    fn new(store: Arc<Mutex<StagedUploads>>, entry: StagedDir) -> Self {
        let dir = entry.dir.clone();
        store.lock().unwrap_or_else(|p| p.into_inner()).pending.push(entry);
        Self { store, dir: Some(dir) }
    }

    fn discard(mut self) {
        let Some(dir) = self.dir.take() else { return };
        let removed = self.store.lock().unwrap_or_else(|p| p.into_inner()).take_pending(&dir);
        drop(removed);
    }
}

impl Drop for PendingRetention {
    fn drop(&mut self) {
        let Some(dir) = self.dir.take() else { return };
        let evicted = self.store.lock().unwrap_or_else(|p| p.into_inner()).commit(&dir);
        drop(evicted);
    }
}

/// Whether a `set_files` error proves the browser never installed the staged files on the input.
fn is_pre_install_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(cause.downcast_ref::<DriverError>(), Some(DriverError::Unsupported(_) | DriverError::Refused(_)))
    })
}

async fn staged_uploads(ctx: &ToolContext, tab: TabId) -> Result<Arc<Mutex<StagedUploads>>> {
    let state = ctx.state(tab).await?;
    Ok(state.get_or_insert(|| Arc::new(Mutex::new(StagedUploads::default()))).await)
}

fn is_stageable_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') || name.contains('\0') {
        return false;
    }
    #[cfg(windows)]
    if name.contains(':') {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!((components.next(), components.next()), (Some(Component::Normal(_)), None))
}

/// Native `set_files` derives `File.type` from the filename extension, so an explicit `mimeType` that differs from
/// the extension (or has no known extension) stays on the copy route to preserve it.
fn mime_matches_extension(file: &InlineFile) -> bool {
    let Some(explicit) = file.mime_type.as_deref().filter(|mime| !mime.is_empty()) else {
        return true;
    };
    let expected = mime_type(Path::new(&file.name));
    !expected.is_empty() && explicit.eq_ignore_ascii_case(expected)
}

/// Gives each staged file its own private `0700` slot directory so duplicate (or case-colliding) names never collide
/// while preserving the exact basename the browser reports.
fn create_staged_slot(root: &Path, index: usize, name: &str) -> Option<PathBuf> {
    let slot = root.join(index.to_string());
    browse_core::files::create_private_dir(&slot).ok()?;
    Some(slot.join(name))
}

fn create_staged_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// ECMAScript's maximum `Date` timestamp in milliseconds; beyond it, `File.lastModified` is out of range and can
/// lose precision in IEEE-754 numbers even when a 64-bit filesystem accepts the `mtime`.
const MAX_JS_TIME_MS: u64 = 8_640_000_000_000_000;

fn set_modified_ms(file: &std::fs::File, millis: u64) -> bool {
    if millis > MAX_JS_TIME_MS {
        return false;
    }
    let Some(target) = SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(millis)) else {
        return false;
    };
    if file.set_modified(target).is_err() {
        return false;
    }
    let actual = file
        .metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis());
    actual == Some(u128::from(millis))
}

/// Stages inline bytes and files from shared directories into a fresh private directory so a local browser can load
/// them through native `set_files` and emit trusted `input`/`change` events. Already-private paths stay in place.
///
/// Returns `Ok(None)` when staging cannot preserve the upload's metadata or fails on temp-dir I/O, so the caller
/// falls back to `copy`. Returns `Err` if a shared-directory source fails re-validation while being opened.
fn stage_for_paths(files: &[UploadFile], roots: &[PathBuf]) -> Result<Option<(Vec<String>, StagedDir)>> {
    let mut inline_total = 0u64;
    for file in files {
        if let UploadFile::Inline(inline) = file {
            if !is_stageable_name(&inline.name) || !mime_matches_extension(inline) {
                return Ok(None);
            }
            inline_total = inline_total.saturating_add(inline.bytes.len() as u64);
            if inline_total > MAX_UPLOAD_BYTES {
                return Ok(None);
            }
        }
    }
    let Some(mut staged) = StagedDir::create() else {
        return Ok(None);
    };
    let mut paths = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        match file {
            UploadFile::Path(path) if private_for_paths(path) => {
                paths.push(path.clone());
            }
            UploadFile::Path(path) => {
                let Some(name) = Path::new(path).file_name().and_then(|n| n.to_str()).filter(|n| is_stageable_name(n)) else {
                    return Ok(None);
                };
                // Open with O_NOFOLLOW and re-verify against the roots so a file in a shared folder cannot be swapped.
                let source = open_upload(path, roots)?;
                let Ok(meta) = source.metadata() else {
                    return Ok(None);
                };
                let Some(remaining) = MAX_UPLOAD_BYTES.checked_sub(staged.bytes) else {
                    return Ok(None);
                };
                if meta.len() > remaining {
                    return Ok(None);
                }
                let Some(dest_path) = create_staged_slot(&staged.dir, index, name) else {
                    return Ok(None);
                };
                let Ok(mut dest) = create_staged_file(&dest_path) else {
                    return Ok(None);
                };
                let mut limited = source.take(remaining + 1);
                let Ok(copied) = std::io::copy(&mut limited, &mut dest) else {
                    return Ok(None);
                };
                if copied > remaining || dest.flush().is_err() {
                    return Ok(None);
                }
                if let Ok(modified) = meta.modified()
                    && dest.set_modified(modified).is_err()
                {
                    return Ok(None);
                }
                let Some(dest_str) = dest_path.to_str() else {
                    return Ok(None);
                };
                staged.bytes += copied;
                paths.push(dest_str.to_string());
            }
            UploadFile::Inline(inline) => {
                let len = inline.bytes.len() as u64;
                if staged.bytes.saturating_add(len) > MAX_UPLOAD_BYTES {
                    return Ok(None);
                }
                let Some(dest_path) = create_staged_slot(&staged.dir, index, &inline.name) else {
                    return Ok(None);
                };
                let Ok(mut dest) = create_staged_file(&dest_path) else {
                    return Ok(None);
                };
                if dest.write_all(&inline.bytes).is_err() || dest.flush().is_err() {
                    return Ok(None);
                }
                if let Some(millis) = inline.last_modified
                    && !set_modified_ms(&dest, millis)
                {
                    return Ok(None);
                }
                let Some(dest_str) = dest_path.to_str() else {
                    return Ok(None);
                };
                staged.bytes += len;
                paths.push(dest_str.to_string());
            }
        }
    }
    Ok(Some((paths, staged)))
}

/// Proves the browser reads this filesystem before the real input is touched: a detached input gets a sentinel file
/// browse just wrote, then the real paths, and the page must open and match every file's size and mtime. False means
/// copy instead (the browser refused, can't read a file, or sees another filesystem); connection failures are errors.
async fn probe_paths(page: &Arc<TabPage>, input: &crate::page::Element, paths: &[String]) -> Result<bool> {
    let Some(sentinel) = Sentinel::create() else { return Ok(false) };
    let probe = match page.call_element_result(&input.frame, "uploadProbeInput", vec![], false).await? {
        ElementOr::Element(element) => element,
        ElementOr::Status(_) => bail!("upload: the page did not give browse a file input to check"),
    };
    let result = probe_files(page, &probe, &sentinel, paths).await;
    page.release_object(&probe).await;
    result
}

async fn probe_files(page: &Arc<TabPage>, probe: &crate::page::Element, sentinel: &Sentinel, paths: &[String]) -> Result<bool> {
    if !set_probe_files(page, probe, std::slice::from_ref(&sentinel.path)).await? {
        return Ok(false);
    }
    let read = page.call_element(probe, "uploadFiles", vec![], false).await?;
    let one = read.as_array().is_some_and(|files| files.len() == 1);
    if !one || page.call_element(probe, "uploadText", vec![], false).await?.as_str() != Some(sentinel.nonce.as_str()) {
        return Ok(false);
    }
    let bufs: Vec<std::path::PathBuf> = paths.iter().map(std::path::PathBuf::from).collect();
    if !set_probe_files(page, probe, &bufs).await? {
        return Ok(false);
    }
    let read = page.call_element(probe, "uploadFiles", vec![], false).await?;
    let Some(files) = read.as_array().filter(|files| files.len() == paths.len()) else { return Ok(false) };
    for (file, path) in files.iter().zip(paths) {
        let Ok(metadata) = std::fs::symlink_metadata(path) else { return Ok(false) };
        if !metadata.is_file() {
            return Ok(false);
        }
        let modified = metadata.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64);
        if file.get("size").and_then(Value::as_u64) != Some(metadata.len()) || file.get("lastModified").and_then(Value::as_u64) != modified {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn set_probe_files(page: &Arc<TabPage>, probe: &crate::page::Element, paths: &[std::path::PathBuf]) -> Result<bool> {
    page.ensure_no_dialog().await?;
    let sent = tokio::select! {
        result = page.driver().set_files(&probe.handle, paths) => result,
        _ = page.dialog_pauses() => {
            return Err(page.ensure_no_dialog().await.err().unwrap_or_else(|| anyhow!("The page opened a dialog while browse checked the file paths; answer it with the dialog tool and try again")));
        }
    };
    match sent {
        Ok(_) => Ok(true),
        Err(DriverError::Protocol(_) | DriverError::Refused(_) | DriverError::Unsupported(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// A private file browse writes for a probe; the page reading its nonce proves both sides share a filesystem. The
/// nonce is not a secret: it only proves the file is the one browse just wrote on that filesystem.
struct Sentinel {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
    nonce: String,
}

impl Sentinel {
    /// None when a private folder or file can't be made or written; the upload then copies instead.
    fn create() -> Option<Sentinel> {
        for _ in 0..4 {
            let suffix = browse_core::rand::try_random_hex(8)?;
            let nonce = browse_core::rand::try_random_hex(32)?;
            let dir = std::env::temp_dir().join(format!("browse-upload-probe-{}-{suffix}", std::process::id()));
            match browse_core::files::create_private_dir(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
            let sentinel = Sentinel { path: dir.join("sentinel"), dir, nonce };
            browse_core::files::write_private(&sentinel.path, sentinel.nonce.as_bytes()).ok()?;
            return Some(sentinel);
        }
        None
    }
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Puts files into a file input as in-memory File objects: browse reads them where it runs and sends the bytes.
async fn set_files_by_copy(page: &Arc<TabPage>, input: &crate::page::Element, files: &[UploadFile]) -> Result<()> {
    let mut total = 0u64;
    for file in files {
        total += match file {
            UploadFile::Path(path) => std::fs::metadata(path).map(|m| m.len()).map_err(|e| anyhow!("upload: {path}: {e}"))?,
            UploadFile::Inline(file) => file.bytes.len() as u64,
        };
    }
    if total > MAX_UPLOAD_BYTES {
        bail!("upload: the files are {:.1} MB together; browse uploads at most {} MB per call", total as f64 / 1_048_576.0, MAX_UPLOAD_BYTES / 1_048_576);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok();
    let stamp = now.map(|d| d.as_nanos()).unwrap_or(0);
    let now_ms = now.map(|d| d.as_millis() as u64).unwrap_or(0);
    let mut sent_files = Vec::new();
    let ids: Vec<String> = (0..files.len()).map(|i| format!("{stamp:x}-{i}")).collect();
    let sent = async {
        for (file, id) in files.iter().zip(&ids) {
            let (name, mime, last_modified) = match file {
                UploadFile::Path(path) => {
                    let path = std::path::Path::new(path);
                    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
                    (path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), mime_type(path).to_string(), modified)
                }
                UploadFile::Inline(file) => {
                    let mime = file.mime_type.clone().filter(|mime| !mime.is_empty()).unwrap_or_else(|| mime_type(std::path::Path::new(&file.name)).to_string());
                    (file.name.clone(), mime, file.last_modified.unwrap_or(now_ms))
                }
            };
            match file {
                UploadFile::Path(path) => {
                    let bytes = tokio::fs::read(path).await.map_err(|e| anyhow!("upload: {path}: {e}"))?;
                    send_upload_chunks(page, &input.frame, id, &bytes).await?;
                }
                UploadFile::Inline(file) => send_upload_chunks(page, &input.frame, id, &file.bytes).await?,
            }
            sent_files.push(json!({
                "id": id,
                "name": name,
                "mime": mime,
                "lastModified": last_modified,
            }));
        }
        page.call_element(input, "uploadFinish", vec![v(&sent_files)], false).await
    }
    .await;
    match sent {
        Ok(status) => upload_status(status.as_str()),
        Err(error) => {
            let _ = page.call_value(&input.frame, "uploadAbort", vec![v(&ids)], false).await;
            Err(error)
        }
    }
}

/// Sends one file's bytes to the page as base64 chunks; uploadFinish assembles them into a File.
async fn send_upload_chunks(page: &Arc<TabPage>, frame: &str, id: &str, bytes: &[u8]) -> Result<()> {
    for chunk in bytes.chunks(UPLOAD_CHUNK) {
        let encoded = base64::engine::general_purpose::STANDARD.encode(chunk);
        page.call_value(frame, "uploadChunk", vec![v(id), v(encoded)], false).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inline_uploads_parse_alone_and_mixed_with_paths() {
        let files = parse_upload_files(Some(&json!("/tmp/a.txt"))).unwrap();
        assert!(matches!(&files[0], UploadFile::Path(path) if path == "/tmp/a.txt"));

        let files = parse_upload_files(Some(&json!([
            "/tmp/a.txt",
            { "name": "notes.txt", "data": "aGVsbG8=", "mimeType": "text/plain", "lastModified": 1_700_000_000_000u64 },
        ])))
        .unwrap();
        assert_eq!(files.len(), 2);
        assert!(matches!(&files[0], UploadFile::Path(path) if path == "/tmp/a.txt"));
        let UploadFile::Inline(inline) = &files[1] else { panic!("expected an inline file") };
        assert_eq!(inline.name, "notes.txt");
        assert_eq!(&*inline.bytes, b"hello");
        assert_eq!(inline.mime_type.as_deref(), Some("text/plain"));
        assert_eq!(inline.last_modified, Some(1_700_000_000_000));
        assert_eq!(files[1].name(), "notes.txt");

        // mimeType and lastModified are optional.
        let files = parse_upload_files(Some(&json!([{ "name": "blob.bin", "data": "AAEC" }]))).unwrap();
        let UploadFile::Inline(inline) = &files[0] else { panic!("expected an inline file") };
        assert_eq!(&*inline.bytes, &[0, 1, 2]);
        assert_eq!(inline.mime_type, None);
        assert_eq!(inline.last_modified, None);

        // A single object is one file, like a single path (the schema allows files: { name, data }).
        let files = parse_upload_files(Some(&json!({ "name": "only.txt", "data": "aGVsbG8=" }))).unwrap();
        assert_eq!(files.len(), 1);
        let UploadFile::Inline(inline) = &files[0] else { panic!("expected an inline file") };
        assert_eq!(&*inline.bytes, b"hello");

        // Line-wrapped data and base64 that lost its padding both decode.
        let files = parse_upload_files(Some(&json!({ "name": "wrapped.txt", "data": "aGVs\nbG8" }))).unwrap();
        let UploadFile::Inline(inline) = &files[0] else { panic!("expected an inline file") };
        assert_eq!(&*inline.bytes, b"hello");

        // An empty file is a file too.
        let files = parse_upload_files(Some(&json!([{ "name": "empty.txt", "data": "" }]))).unwrap();
        let UploadFile::Inline(inline) = &files[0] else { panic!("expected an inline file") };
        assert!(inline.bytes.is_empty());
    }

    #[test]
    fn inline_uploads_reject_bad_names_data_and_options() {
        for name in ["", ".", "..", "a/b.txt", "..\\b.txt"] {
            let error = parse_upload_files(Some(&json!([{ "name": name, "data": "aGVsbG8=" }]))).unwrap_err().to_string();
            assert!(error.contains("plain file name"), "{name:?}: {error}");
        }
        for data in ["not base64!", "aGVsbG8==="] {
            let error = parse_upload_files(Some(&json!([{ "name": "a.txt", "data": data }]))).unwrap_err().to_string();
            assert!(error.contains("valid base64"), "{data:?}: {error}");
        }
        // Refused from the encoded length alone, before decoding.
        let oversized = "A".repeat((MAX_UPLOAD_BYTES as usize / 3 + 1) * 4);
        let error = parse_upload_files(Some(&json!([{ "name": "big.bin", "data": oversized }]))).unwrap_err().to_string();
        assert!(error.contains("uploads at most 50 MB per call"), "{error}");
        // Far over the cap is refused before the whitespace copy, from the raw length.
        let huge = "A".repeat(MAX_UPLOAD_BYTES as usize * 3);
        let error = parse_upload_files(Some(&json!([{ "name": "huge.bin", "data": huge }]))).unwrap_err().to_string();
        assert!(error.contains("too much data to decode"), "{error}");
        let error = parse_upload_files(Some(&json!([{ "name": "a.txt" }]))).unwrap_err().to_string();
        assert!(error.contains("needs data as base64"), "{error}");
        let error = parse_upload_files(Some(&json!([{ "data": "aGVsbG8=" }]))).unwrap_err().to_string();
        assert!(error.contains("needs a name"), "{error}");
        let error = parse_upload_files(Some(&json!([{ "name": "a.txt", "data": "aGVsbG8=", "mimeType": 1 }]))).unwrap_err().to_string();
        assert!(error.contains("mimeType must be a string"), "{error}");
        let error = parse_upload_files(Some(&json!([{ "name": "a.txt", "data": "aGVsbG8=", "lastModified": "now" }]))).unwrap_err().to_string();
        assert!(error.contains("lastModified must be milliseconds"), "{error}");
        assert!(parse_upload_files(Some(&json!(42))).is_err());
        assert!(parse_upload_files(Some(&json!([42]))).is_err());
        assert!(parse_upload_files(None).is_err());
    }

    #[test]
    fn upload_paths_must_be_inside_roots() {
        let base = std::env::temp_dir().join(format!("browse-page-files-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.join("sub"), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let file = root.join("sub/a.txt");
        std::fs::write(&file, b"hi").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let roots = vec![root.clone()];
        assert!(check_upload(file.to_str().unwrap(), &roots).is_ok());
        let error = check_upload("relative.txt", &roots).unwrap_err().to_string();
        assert!(error.contains("inline as { name, data }"), "{error}");
        // An existing path outside the roots gets the same way out.
        let outside = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
        let error = check_upload(outside.to_str().unwrap(), &roots).unwrap_err().to_string();
        assert!(error.contains("inline as { name, data }"), "{error}");
        assert!(check_upload(root.to_str().unwrap(), &roots).is_err());
        #[cfg(unix)]
        {
            let link = root.join("link.txt");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(check_upload(link.to_str().unwrap(), &roots).is_err());
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staging_writes_private_files_preserves_mtime_and_avoids_name_collisions() {
        let files = vec![
            UploadFile::Inline(InlineFile {
                name: "report.txt".into(),
                bytes: Arc::from(b"first".as_slice()),
                mime_type: Some("text/plain".into()),
                last_modified: Some(1_700_000_000_000),
            }),
            UploadFile::Inline(InlineFile {
                name: "report.txt".into(),
                bytes: Arc::from(b"second".as_slice()),
                mime_type: None,
                last_modified: None,
            }),
        ];
        let (paths, staged) = stage_for_paths(&files, &[]).unwrap().expect("staged");
        assert_eq!(paths.len(), 2);
        assert_ne!(paths[0], paths[1]);
        assert_eq!(staged.bytes, 11);
        for (path, expected) in paths.iter().zip([b"first".as_slice(), b"second".as_slice()]) {
            let p = Path::new(path);
            assert_eq!(p.file_name().and_then(|n| n.to_str()), Some("report.txt"));
            assert!(private_for_paths(path), "{path}");
            assert_eq!(std::fs::read(p).unwrap(), expected);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(std::fs::metadata(p).unwrap().mode() & 0o777, 0o600);
                assert_eq!(std::fs::metadata(p.parent().unwrap()).unwrap().mode() & 0o777, 0o700);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&staged.dir).unwrap().mode() & 0o777, 0o700);
        }
        let mtime = std::fs::metadata(&paths[0])
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        assert_eq!(mtime, 1_700_000_000_000);

        let dir = staged.dir.clone();
        assert!(dir.exists());
        drop(staged);
        assert!(!dir.exists());
    }

    #[test]
    fn staging_skips_mismatched_mime_bad_names_and_overflowing_mtime() {
        let inline = |name: &str, mime: Option<&str>, last_modified: Option<u64>| {
            vec![UploadFile::Inline(InlineFile {
                name: name.into(),
                bytes: Arc::from(b"ok".as_slice()),
                mime_type: mime.map(str::to_string),
                last_modified,
            })]
        };
        assert!(stage_for_paths(&inline("data.bin", Some("text/csv"), None), &[]).unwrap().is_none());
        assert!(stage_for_paths(&inline("README", Some("text/plain"), None), &[]).unwrap().is_none());
        assert!(stage_for_paths(&inline("data.txt", Some("application/json"), None), &[]).unwrap().is_none());
        assert!(stage_for_paths(&inline("notes.txt", Some("TEXT/PLAIN"), None), &[]).unwrap().is_some());
        assert!(stage_for_paths(&inline("blob.bin", Some(""), None), &[]).unwrap().is_some());
        assert!(stage_for_paths(&inline("blob.bin", None, None), &[]).unwrap().is_some());
        for bad in ["", ".", "..", "../x.txt", "a/b.txt", "a\\b.txt", "a\0b.txt"] {
            assert!(stage_for_paths(&inline(bad, None, None), &[]).unwrap().is_none(), "{bad:?}");
        }
        assert!(stage_for_paths(&inline("notes.txt", None, Some(u64::MAX)), &[]).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn staging_copies_shared_dir_file_and_keeps_private_path_in_place() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let base = std::env::temp_dir().join(format!("browse-page-stage-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let priv_dir = root.join("priv");
        std::fs::create_dir_all(&priv_dir).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o775)).unwrap();
        std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let shared = root.join("shared.txt");
        let keep = priv_dir.join("keep.txt");
        std::fs::write(&shared, b"shared").unwrap();
        std::fs::write(&keep, b"keep").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&keep, std::fs::Permissions::from_mode(0o600)).unwrap();

        let roots = vec![root.clone()];
        let shared_real = check_upload(shared.to_str().unwrap(), &roots).unwrap().display().to_string();
        let keep_real = check_upload(keep.to_str().unwrap(), &roots).unwrap().display().to_string();
        assert!(!private_for_paths(&shared_real));
        assert!(private_for_paths(&keep_real));

        let files = vec![UploadFile::Path(shared_real.clone()), UploadFile::Path(keep_real.clone())];
        let (paths, staged) = stage_for_paths(&files, &roots).unwrap().expect("staged");
        assert_ne!(paths[0], shared_real);
        assert!(Path::new(&paths[0]).starts_with(&staged.dir));
        assert!(private_for_paths(&paths[0]));
        assert_eq!(std::fs::metadata(&paths[0]).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"shared");
        assert_eq!(paths[1], keep_real);
        assert_eq!(staged.bytes, 6);

        let link = root.join("link.txt");
        std::os::unix::fs::symlink(&shared, &link).unwrap();
        assert!(stage_for_paths(&[UploadFile::Path(link.display().to_string())], &roots).is_err());

        drop(staged);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_uploads_evicts_oldest_by_count_and_bytes() {
        let make = |bytes: u64| {
            let mut dir = StagedDir::create().expect("temp dir");
            dir.bytes = bytes;
            let path = dir.dir.clone();
            (dir, path)
        };
        let mut store = StagedUploads::default();
        let (d1, p1) = make(4);
        let (d2, p2) = make(4);
        let (d3, p3) = make(4);
        let (d4, p4) = make(8);

        assert!(store.retain_with_limits(d1, 2, 10).is_empty());
        assert!(store.retain_with_limits(d2, 2, 10).is_empty());
        let evicted = store.retain_with_limits(d3, 2, 10);
        assert_eq!(evicted.len(), 1);
        drop(evicted);
        assert!(!p1.exists());
        assert!(p2.exists() && p3.exists());
        assert_eq!(store.bytes, 8);

        let evicted = store.retain_with_limits(d4, 2, 10);
        assert_eq!(evicted.len(), 2);
        drop(evicted);
        assert!(!p2.exists() && !p3.exists());
        assert!(p4.exists());
        assert_eq!(store.bytes, 8);

        drop(store);
        assert!(!p4.exists());
    }

    #[test]
    fn pending_retention_never_evicts_in_flight_entries() {
        let make = |bytes: u64, name: &str| {
            let mut dir = StagedDir::create().expect("temp dir");
            let file = dir.dir.join(name);
            std::fs::write(&file, name.as_bytes()).unwrap();
            dir.bytes = bytes;
            let path = dir.dir.clone();
            (dir, path, file)
        };
        let chunk = 33 * 1024 * 1024;
        let store = Arc::new(Mutex::new(StagedUploads::default()));
        let (d1, p1, f1) = make(chunk, "one.txt");
        let (d2, p2, f2) = make(chunk, "two.txt");
        let (d3, p3, f3) = make(chunk, "three.txt");

        assert!(store.lock().unwrap().retain_with_limits(d1, MAX_STAGED_DIRS, MAX_STAGED_BYTES).is_empty());
        let pending2 = PendingRetention::new(store.clone(), d2);
        let pending3 = PendingRetention::new(store.clone(), d3);
        assert!(f1.exists() && f2.exists() && f3.exists());
        assert_eq!(store.lock().unwrap().bytes, chunk);

        // Committing d3 evicts committed d1 (33 + 33 > 64 MiB) but never still-pending d2.
        drop(pending3);
        assert!(!f1.exists() && !p1.exists());
        assert!(f2.exists() && f3.exists());
        {
            let guard = store.lock().unwrap();
            assert_eq!(guard.dirs.len(), 1);
            assert_eq!(guard.dirs[0].dir, p3);
            assert_eq!(guard.pending.len(), 1);
            assert_eq!(guard.bytes, chunk);
        }

        // Discarding d2 removes only d2 and leaves committed d3 intact.
        pending2.discard();
        assert!(!f2.exists() && !p2.exists());
        assert!(f3.exists());
        {
            let guard = store.lock().unwrap();
            assert_eq!(guard.dirs.len(), 1);
            assert_eq!(guard.dirs[0].dir, p3);
            assert!(guard.pending.is_empty());
            assert_eq!(guard.bytes, chunk);
        }

        drop(store);
        assert!(!f3.exists() && !p3.exists());
    }

    enum FakeUploadMode {
        #[cfg(unix)]
        RefuseStagedProbe {
            replace_path: PathBuf,
            replacement: Vec<u8>,
        },
        Accept,
        Hang,
        OpenDialog,
        Interrupt,
        Timeout,
        Refuse,
        Unsupported,
    }

    struct FakeUploadTab {
        events: tokio::sync::broadcast::Sender<browse_core::PageEvent>,
        mode: FakeUploadMode,
        probe_files: Mutex<Vec<PathBuf>>,
        probed_staged: Mutex<Vec<PathBuf>>,
        real_paths: Mutex<Vec<PathBuf>>,
        copied_bytes: Mutex<Vec<u8>>,
        finished: Mutex<Option<Value>>,
        dispatched: tokio::sync::Notify,
    }

    impl FakeUploadTab {
        fn new(mode: FakeUploadMode) -> Arc<Self> {
            Arc::new(Self {
                events: tokio::sync::broadcast::channel(16).0,
                mode,
                probe_files: Mutex::new(Vec::new()),
                probed_staged: Mutex::new(Vec::new()),
                real_paths: Mutex::new(Vec::new()),
                copied_bytes: Mutex::new(Vec::new()),
                finished: Mutex::new(None),
                dispatched: tokio::sync::Notify::new(),
            })
        }
    }

    #[async_trait::async_trait]
    impl browse_core::CaptureDriver for FakeUploadTab {
        async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> {
            Err(DriverError::Unsupported("console"))
        }
        async fn network(&self, _: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> {
            Err(DriverError::Unsupported("network"))
        }
        async fn body(&self, _: &browse_core::RequestId, _: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl TabDriver for FakeUploadTab {
        fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> {
            self.events.subscribe()
        }
        async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> {
            Ok(vec![browse_core::Frame {
                id: browse_core::FrameId::from("top"),
                parent: None,
                url: "about:blank".into(),
                name: String::new(),
                document: browse_core::DocumentId(1),
            }])
        }
        async fn navigate(&self, _: &str, _: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> {
            Err(DriverError::Unsupported("navigate"))
        }
        async fn reload(&self, _: bool) -> browse_core::DriverResult<()> {
            Err(DriverError::Unsupported("reload"))
        }
        async fn traverse_history(&self, _: i32) -> browse_core::DriverResult<bool> {
            Ok(false)
        }
        async fn evaluate(&self, realm: &browse_core::Realm, _: &str, _: browse_core::CallOptions) -> browse_core::Eval {
            Ok(Ok(browse_core::Evaluated::Object(browse_core::RemoteRef::new(
                realm.frame.clone(),
                browse_core::World::Isolated,
                browse_core::DocumentId(1),
                "helpers",
            ))))
        }
        async fn call(
            &self,
            _: &browse_core::Receiver,
            declaration: &str,
            args: &[browse_core::Arg],
            _: browse_core::CallOptions,
        ) -> browse_core::Eval {
            let spec: Vec<Value> = match args.first() {
                Some(browse_core::Arg::Json(Value::String(raw))) => serde_json::from_str(raw).unwrap(),
                _ => Vec::new(),
            };
            if declaration.contains("this.uploadCheck(") {
                return Ok(Ok(browse_core::Evaluated::Json(json!("ok"))));
            }
            if declaration.contains("this.uploadProbeInput(") {
                return Ok(Ok(browse_core::Evaluated::Node(browse_core::RemoteRef::new(
                    browse_core::FrameId::from("top"),
                    browse_core::World::Isolated,
                    browse_core::DocumentId(1),
                    "probe",
                ))));
            }
            if declaration.contains("this.uploadFiles(") {
                let files = self.probe_files.lock().unwrap().clone();
                let entries: Vec<Value> = files
                    .iter()
                    .map(|path| {
                        let meta = std::fs::metadata(path).unwrap();
                        let modified = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                            .map(|d| d.as_millis() as u64);
                        json!({ "size": meta.len(), "lastModified": modified })
                    })
                    .collect();
                return Ok(Ok(browse_core::Evaluated::Json(Value::Array(entries))));
            }
            if declaration.contains("this.uploadText(") {
                let first = self.probe_files.lock().unwrap().first().cloned().unwrap();
                let text = std::fs::read_to_string(first).unwrap();
                return Ok(Ok(browse_core::Evaluated::Json(Value::String(text))));
            }
            if declaration.contains("this.uploadChunk(") {
                let encoded = spec[1]["v"].as_str().unwrap();
                let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
                self.copied_bytes.lock().unwrap().extend_from_slice(&bytes);
                return Ok(Ok(browse_core::Evaluated::Json(Value::Null)));
            }
            if declaration.contains("this.uploadFinish(") {
                *self.finished.lock().unwrap() = Some(spec[1]["v"].clone());
                return Ok(Ok(browse_core::Evaluated::Json(json!("ok"))));
            }
            Ok(Ok(browse_core::Evaluated::Json(Value::Null)))
        }
        async fn release(&self, _: Vec<browse_core::RemoteRef>) {}
        async fn adopt(&self, _: &browse_core::RemoteRef, _: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, _: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> {
            Ok(None)
        }
        async fn set_files(&self, input: &browse_core::RemoteRef, paths: &[PathBuf]) -> browse_core::DriverResult<()> {
            if input.token() == "probe" {
                let is_sentinel = paths.len() == 1 && paths[0].file_name().and_then(|n| n.to_str()) == Some("sentinel");
                if !is_sentinel {
                    *self.probed_staged.lock().unwrap() = paths.to_vec();
                    #[cfg(unix)]
                    if let FakeUploadMode::RefuseStagedProbe { replace_path, replacement } = &self.mode {
                        let tmp = replace_path.with_file_name("shared.txt.new");
                        std::fs::write(&tmp, replacement).unwrap();
                        std::fs::rename(&tmp, replace_path).unwrap();
                        return Err(DriverError::Refused("no file access".into()));
                    }
                }
                *self.probe_files.lock().unwrap() = paths.to_vec();
                return Ok(());
            }
            *self.real_paths.lock().unwrap() = paths.to_vec();
            match &self.mode {
                #[cfg(unix)]
                FakeUploadMode::RefuseStagedProbe { .. } => unreachable!("probe should have been refused"),
                FakeUploadMode::Accept => Ok(()),
                FakeUploadMode::Hang => {
                    self.dispatched.notify_one();
                    std::future::pending().await
                }
                FakeUploadMode::OpenDialog => {
                    let _ = self.events.send(browse_core::PageEvent::DialogOpened(browse_core::Dialog {
                        kind: browse_core::DialogKind::Alert,
                        message: "changed".into(),
                        default_prompt: String::new(),
                        url: "about:blank".into(),
                    }));
                    std::future::pending().await
                }
                FakeUploadMode::Interrupt => Err(DriverError::Interrupted { message: "lost".into(), reattached: false }),
                FakeUploadMode::Timeout => Err(DriverError::Timeout(Duration::from_secs(1))),
                FakeUploadMode::Refuse => Err(DriverError::Refused("blocked".into())),
                FakeUploadMode::Unsupported => Err(DriverError::Unsupported("set_files")),
            }
        }
        async fn pointer(&self, _: browse_core::PointerEvent) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn key(&self, _: browse_core::KeyEvent) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn insert_text(&self, _: &str) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn drag(
            &self,
            _: (f64, f64),
            _: (f64, f64),
            _: &[browse_core::PointerStep],
            _: browse_core::Modifiers,
        ) -> browse_core::DragDelivery {
            browse_core::DragDelivery::Acked(browse_core::DragOutcome::NotDraggable)
        }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> {
            Err(DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> {
            Err(DriverError::Unsupported("screenshot"))
        }
        fn capture(&self) -> &dyn browse_core::CaptureDriver {
            self
        }
    }

    async fn fake_upload_ctx(
        driver: Arc<FakeUploadTab>,
        file_roots: Vec<PathBuf>,
    ) -> (Ctx, Arc<browse_core::TabState>, crate::page::Element) {
        let state = Arc::new(browse_core::TabState::default());
        let browser = browse_core::testing::SingleTabBrowser::new(driver.clone())
            .with_human(true)
            .with_connected_locally(true)
            .with_state(state.clone());
        let ctx = ToolContext { browser: Arc::new(browser), file_roots };
        let tab_state = crate::state::tab(&ctx, 1).await.unwrap();
        let page = TabPage::attach(1, driver).await.unwrap();
        let input = crate::page::Element {
            frame: "top".into(),
            handle: browse_core::RemoteRef::new(
                browse_core::FrameId::from("top"),
                browse_core::World::Isolated,
                browse_core::DocumentId(1),
                "input",
            ),
        };
        (Ctx { ctx, tab_state, page }, state, input)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staged_probe_refusal_copies_verified_snapshot_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("browse-page-stage-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o775)).unwrap();

        let shared = root.join("shared.txt");
        std::fs::write(&shared, b"original snapshot").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o600)).unwrap();

        let roots = vec![root.clone()];
        let shared_real = check_upload(shared.to_str().unwrap(), &roots).unwrap().display().to_string();
        assert!(!private_for_paths(&shared_real));

        let driver = FakeUploadTab::new(FakeUploadMode::RefuseStagedProbe {
            replace_path: shared.clone(),
            replacement: b"replaced content".to_vec(),
        });
        let (c, _state, input) = fake_upload_ctx(driver.clone(), roots).await;

        let via = set_files(&c, &c.page, &input, &[UploadFile::Path(shared_real.clone())], true, true).await.unwrap();
        assert_eq!(via, "copy");
        assert_eq!(std::fs::read(&shared).unwrap(), b"replaced content");
        assert_eq!(*driver.copied_bytes.lock().unwrap(), b"original snapshot");
        let finished = driver.finished.lock().unwrap().clone().expect("uploadFinish called");
        assert_eq!(finished[0]["name"], "shared.txt");

        let probed = driver.probed_staged.lock().unwrap().clone();
        assert_eq!(probed.len(), 1);
        assert_ne!(probed[0], PathBuf::from(&shared_real));
        let staged_dir = probed[0].parent().unwrap().parent().unwrap().to_path_buf();
        assert!(!probed[0].exists());
        assert!(!staged_dir.exists());
        assert!(staged_uploads(&c.ctx, 1).await.unwrap().lock().unwrap().dirs.is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn staged_dir_stays_retained_on_cancel_dialog_interrupt_and_timeout() {
        let inline = || {
            vec![UploadFile::Inline(InlineFile {
                name: "note.txt".into(),
                bytes: Arc::from(b"hello".as_slice()),
                mime_type: Some("text/plain".into()),
                last_modified: None,
            })]
        };

        for mode in [FakeUploadMode::Hang, FakeUploadMode::OpenDialog, FakeUploadMode::Interrupt, FakeUploadMode::Timeout] {
            let is_hang = matches!(mode, FakeUploadMode::Hang);
            let is_dialog = matches!(mode, FakeUploadMode::OpenDialog);
            let driver = FakeUploadTab::new(mode);
            let (c, state, input) = fake_upload_ctx(driver.clone(), Vec::new()).await;
            let files = inline();

            if is_hang {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let fut = set_files(&c, &c.page, &input, &files, true, true);
                    tokio::pin!(fut);
                    tokio::select! {
                        res = &mut fut => panic!("expected set_files to stay pending, got {res:?}"),
                        _ = driver.dispatched.notified() => {}
                    }
                })
                .await
                .expect("set_files was never dispatched");
            } else {
                let err = tokio::time::timeout(Duration::from_secs(5), set_files(&c, &c.page, &input, &files, true, true))
                    .await
                    .expect("set_files timed out waiting for fake driver")
                    .unwrap_err();
                if is_dialog {
                    assert!(err.to_string().contains("dialog is open"), "{err}");
                }
            }

            let real = driver.real_paths.lock().unwrap().clone();
            assert_eq!(real.len(), 1);
            let staged_file = real[0].clone();
            let staged_dir = staged_file.parent().unwrap().parent().unwrap().to_path_buf();
            assert_eq!(std::fs::read(&staged_file).unwrap(), b"hello");
            {
                let store = staged_uploads(&c.ctx, 1).await.unwrap();
                let guard = store.lock().unwrap();
                assert_eq!(guard.dirs.len(), 1);
                assert_eq!(guard.dirs[0].dir, staged_dir);
                assert_eq!(guard.bytes, 5);
            }

            drop(c);
            assert!(staged_file.exists(), "staged file must stay alive while TabState lives");
            drop(state);
            assert!(!staged_file.exists());
            assert!(!staged_dir.exists(), "staged dir must be removed when TabState drops");
        }
    }

    #[tokio::test]
    async fn staged_dir_is_removed_on_definitive_pre_install_failure() {
        let prior_bytes = MAX_STAGED_BYTES - 2;
        let inline = || {
            vec![UploadFile::Inline(InlineFile {
                name: "note.txt".into(),
                bytes: Arc::from(b"hello".as_slice()),
                mime_type: Some("text/plain".into()),
                last_modified: None,
            })]
        };
        let seed_prior = |store: &Arc<Mutex<StagedUploads>>| {
            let mut prior = StagedDir::create().expect("temp dir");
            let prior_file = prior.dir.join("prior.txt");
            std::fs::write(&prior_file, b"prior").unwrap();
            prior.bytes = prior_bytes;
            let prior_dir = prior.dir.clone();
            assert!(store.lock().unwrap().retain_with_limits(prior, MAX_STAGED_DIRS, MAX_STAGED_BYTES).is_empty());
            (prior_dir, prior_file)
        };

        for mode in [FakeUploadMode::Refuse, FakeUploadMode::Unsupported] {
            let driver = FakeUploadTab::new(mode);
            let (c, _state, input) = fake_upload_ctx(driver.clone(), Vec::new()).await;
            let store = staged_uploads(&c.ctx, 1).await.unwrap();
            let (prior_dir, prior_file) = seed_prior(&store);

            assert!(set_files(&c, &c.page, &input, &inline(), true, true).await.is_err());
            let real = driver.real_paths.lock().unwrap().clone();
            assert_eq!(real.len(), 1);
            let staged_dir = real[0].parent().unwrap().parent().unwrap().to_path_buf();
            assert!(!real[0].exists());
            assert!(!staged_dir.exists());
            assert_eq!(std::fs::read(&prior_file).unwrap(), b"prior");
            let guard = store.lock().unwrap();
            assert!(guard.pending.is_empty());
            assert_eq!(guard.dirs.len(), 1);
            assert_eq!(guard.dirs[0].dir, prior_dir);
            assert_eq!(guard.bytes, prior_bytes);
        }

        // The same near-cap prior entry is evicted once the new upload commits (on Ok or cancellation).
        for mode in [FakeUploadMode::Accept, FakeUploadMode::Hang] {
            let is_hang = matches!(mode, FakeUploadMode::Hang);
            let driver = FakeUploadTab::new(mode);
            let (c, _state, input) = fake_upload_ctx(driver.clone(), Vec::new()).await;
            let store = staged_uploads(&c.ctx, 1).await.unwrap();
            let (prior_dir, prior_file) = seed_prior(&store);
            let files = inline();

            if is_hang {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let fut = set_files(&c, &c.page, &input, &files, true, true);
                    tokio::pin!(fut);
                    tokio::select! {
                        res = &mut fut => panic!("expected set_files to stay pending, got {res:?}"),
                        _ = driver.dispatched.notified() => {
                            assert_eq!(std::fs::read(&prior_file).unwrap(), b"prior");
                            let guard = store.lock().unwrap();
                            assert_eq!(guard.pending.len(), 1);
                            assert_eq!(guard.dirs.len(), 1);
                            assert_eq!(guard.bytes, prior_bytes);
                        }
                    }
                })
                .await
                .expect("set_files was never dispatched");
            } else {
                let via = set_files(&c, &c.page, &input, &files, true, true).await.unwrap();
                assert_eq!(via, "paths");
            }

            let real = driver.real_paths.lock().unwrap().clone();
            assert_eq!(real.len(), 1);
            let staged_dir = real[0].parent().unwrap().parent().unwrap().to_path_buf();
            assert!(!prior_file.exists());
            assert!(!prior_dir.exists());
            assert_eq!(std::fs::read(&real[0]).unwrap(), b"hello");
            let guard = store.lock().unwrap();
            assert!(guard.pending.is_empty());
            assert_eq!(guard.dirs.len(), 1);
            assert_eq!(guard.dirs[0].dir, staged_dir);
            assert_eq!(guard.bytes, 5);
        }
    }
}
