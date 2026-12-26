//! File upload handling: path validation / base64 inline decoding, file-chooser interception,
//! local path probing, and chunked copy into the page when the browser cannot read local paths directly.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::{Engine, alphabet};
use browse_core::files::{check_upload, private_for_paths};
use browse_core::{DriverError, FileChooser, FileChooserArm, TabDriver, ToolContext, ToolOutput};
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
            let sent = set_files(c, &c.page, &target, &files, c.ctx.browser.connected_locally(c.page.tab()).await).await;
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
            handle.spawn(async move {
                driver.disarm_file_chooser_interception(arm).await;
                drop(lock);
            });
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
async fn set_files(c: &Ctx, page: &Arc<TabPage>, input: &crate::page::Element, files: &[UploadFile], connected_locally: bool) -> Result<&'static str> {
    // The target may have taken a while to resolve since the first check: check every path again, for both routes.
    let checked: Vec<UploadFile> = files.iter().map(|file| file.checked(&c.ctx.file_roots)).collect::<Result<_>>()?;
    upload_status(page.call_element(input, "uploadCheck", vec![v(checked.len())], false).await?.as_str())?;
    // Inline bytes only exist here, so a mix with paths still has to copy everything in.
    let paths: Option<Vec<String>> = checked
        .iter()
        .map(|file| match file {
            UploadFile::Path(path) => Some(path.clone()),
            UploadFile::Inline(_) => None,
        })
        .collect();
    if connected_locally
        && let Some(paths) = paths
        && paths.iter().all(|path| private_for_paths(path))
        && probe_paths(page, input, &paths).await?
    {
        let bufs: Vec<std::path::PathBuf> = paths.iter().map(std::path::PathBuf::from).collect();
        page.guard_dialog(page.driver().set_files(&input.handle, &bufs)).await?;
        return Ok("paths");
    }
    set_files_by_copy(page, input, &checked).await?;
    Ok("copy")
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
}
