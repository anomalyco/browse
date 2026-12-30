//! Protocol-agnostic recording output pipeline: consumes `Screencast` when a driver provides one, or polyfills by
//! polling `TabDriver::screenshot`, writes MJPEG Matroska, and optionally transcodes with ffmpeg.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex as SyncMutex};
use std::time::{Duration, Instant};

use browse_core::{
    ImageFormat, ScreencastFrame, ScreencastOptions, Screenshot, ScreenshotArea, Subscription, TabDriver,
};
use tokio::sync::{Semaphore, oneshot};

use crate::bail_user;
use crate::mkv::{MjpegWriter, jpeg_size};

static FFMPEG: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(2));

pub(crate) type Frame = ScreencastFrame;

pub(crate) trait FrameSink: Send + 'static {
    fn frame(&mut self, frame: Frame);
}

pub(crate) struct Screencast {
    stop_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Screencast {
    pub async fn start<S: FrameSink>(
        driver: Arc<dyn TabDriver>,
        frame_rate: u32,
        quality: u32,
        sink: Arc<SyncMutex<S>>,
    ) -> anyhow::Result<Self> {
        let (stop_tx, mut stopped) = oneshot::channel::<()>();
        let task = if let Some(sc) = driver.capture().screencast() {
            let mut sub: Subscription<ScreencastFrame> = sc
                .start(ScreencastOptions { frame_rate, quality })
                .await?;
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        frame = sub.recv() => match frame {
                            Some(frame) => sink.lock().unwrap().frame(frame),
                            None => break,
                        }
                    }
                }
                browse_core::run_internal(sub.stop()).await;
            })
        } else {
            let interval = Duration::from_millis(1_000 / frame_rate.clamp(1, 10) as u64);
            tokio::spawn(async move {
                let mut next = tokio::time::Instant::now();
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        _ = tokio::time::sleep_until(next) => {
                            let shot = Screenshot {
                                format: ImageFormat::Jpeg,
                                quality: Some(quality as i64),
                                area: ScreenshotArea::Viewport,
                                scale: 1.0,
                            };
                            // A screenshot that never answers must not keep the task alive past stop.
                            let image = tokio::select! {
                                _ = &mut stopped => break,
                                image = browse_core::run_internal(driver.screenshot(shot)) => image,
                            };
                            if let Ok(image) = image {
                                // The screenshot is at device resolution, like a screencast frame's surface.
                                let size = jpeg_size(&image.bytes);
                                sink.lock().unwrap().frame(ScreencastFrame {
                                    jpeg: Arc::new(image.bytes),
                                    device_width: size.map(|(w, _)| w as f64),
                                    device_height: size.map(|(_, h)| h as f64),
                                    at: Instant::now(),
                                    fallback: true,
                                });
                            }
                            next = tokio::time::Instant::now() + interval;
                        }
                    }
                }
            })
        };
        Ok(Self { stop_tx: Some(stop_tx), task: Some(task) })
    }

    pub async fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
    }
}

impl Drop for Screencast {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

pub(crate) async fn still(driver: &dyn TabDriver, quality: u32) -> anyhow::Result<Vec<u8>> {
    Ok(driver
        .screenshot(Screenshot {
            format: ImageFormat::Jpeg,
            quality: Some(quality as i64),
            area: ScreenshotArea::Viewport,
            scale: 1.0,
        })
        .await?
        .bytes)
}

pub(crate) fn recording_size(viewport: &crate::page::Viewport) -> (u32, u32) {
    ((viewport.width as u32 & !1).max(2), (viewport.height as u32 & !1).max(2))
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Container {
    Mkv,
    Webm,
    Mp4,
}

impl Container {
    pub fn from_path(path: &Path) -> anyhow::Result<Self> {
        match path.extension().and_then(|ext| ext.to_str()).map(str::to_ascii_lowercase).as_deref() {
            Some("mkv") => Ok(Container::Mkv),
            Some("webm") => Ok(Container::Webm),
            Some("mp4") => Ok(Container::Mp4),
            _ => bail_user!("the output path must end in .mkv (MJPEG, no ffmpeg needed), .webm or .mp4 (need ffmpeg)"),
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Container::Mkv => "video/x-matroska",
            Container::Webm => "video/webm",
            Container::Mp4 => "video/mp4",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Container::Mkv => "mkv",
            Container::Webm => "webm",
            Container::Mp4 => "mp4",
        }
    }
}

pub(crate) async fn check_encoder(container: Container) -> anyhow::Result<()> {
    if container == Container::Mkv {
        return Ok(());
    }
    let mut command = tokio::process::Command::new("ffmpeg");
    command.arg("-version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let found = browse_core::sys::no_window_tokio(&mut command).status().await.is_ok_and(|status| status.success());
    if !found {
        bail_user!("ffmpeg is needed for .{} output and wasn't found; record to .mkv instead", container.name());
    }
    Ok(())
}

pub(crate) struct WriterResult {
    pub frames: u64,
    /// Where the last frame stops showing.
    pub end_ms: u64,
    pub pixel_size: Option<(u32, u32)>,
}

/// The frames in a .webm or .mp4: ffmpeg resamples the MJPEG timeline, which ends at `end_ms`, to a constant
/// `frame_rate`.
pub(crate) fn transcoded_frames(end_ms: u64, frame_rate: u32) -> u64 {
    ((end_ms * frame_rate as u64 + 500) / 1_000).max(1)
}

pub(crate) enum WriterMessage {
    Frame { jpeg: Arc<Vec<u8>>, timestamp_ms: u64, duration_ms: u64 },
}

pub(crate) fn write_mkv(
    file: std::fs::File,
    messages: std::sync::mpsc::Receiver<WriterMessage>,
) -> std::io::Result<WriterResult> {
    let mut file = Some(file);
    let mut writer: Option<MjpegWriter<std::io::BufWriter<std::fs::File>>> = None;
    let mut pixel_size = None;
    for message in messages {
        let WriterMessage::Frame { jpeg, timestamp_ms, duration_ms } = message;
        if let Some(file) = file.take() {
            let size = jpeg_size(&jpeg).unwrap_or((2, 2));
            pixel_size = Some(size);
            writer = Some(MjpegWriter::new(std::io::BufWriter::with_capacity(1 << 20, file), size.0, size.1)?);
        }
        if let Some(writer) = writer.as_mut() {
            writer.write_frame(&jpeg, timestamp_ms, duration_ms)?;
        }
    }
    let Some(writer) = writer else { return Err(std::io::Error::other("no video frames were captured")) };
    let (frames, end_ms) = (writer.frames(), writer.end_ms());
    let file = writer.finish()?;
    file.into_inner().map_err(|error| error.into_error())?.sync_all()?;
    Ok(WriterResult { frames, end_ms, pixel_size })
}

pub(crate) async fn finalize_output(
    roots: &[PathBuf],
    mkv: &Path,
    output: &Path,
    container: Container,
    frame_rate: u32,
    size: (u32, u32),
    surface_width: Option<f64>,
) -> anyhow::Result<()> {
    let operation = "recording path";
    if container == Container::Mkv {
        let committed = crate::files::commit(roots, mkv, output, operation);
        if committed.is_err() {
            let _ = std::fs::remove_file(mkv);
        }
        return committed;
    }
    let (width, height) = size;
    let surface = surface_width.map_or(width, |w| w.round().max(2.0) as u32);
    let filter = format!(
        "scale=min(iw\\,{surface}):-1:flags=lanczos,pad=ceil(max(iw\\,{width})/2)*2:ceil(max(ih\\,{height})/2)*2:0:0:gray,crop={width}:{height}:0:0,scale=out_range=tv,format=yuv420p"
    );
    let codec: &[&str] = match container {
        Container::Webm => &["-c:v", "libvpx", "-crf", "4", "-deadline", "good", "-cpu-used", "4", "-b:v", "6M", "-threads", "2"],
        _ => &["-c:v", "libx264", "-preset", "fast", "-crf", "14", "-tune", "animation", "-movflags", "+faststart"],
    };
    let partial = crate::files::partial_path(output, container.name());
    let _permit = FFMPEG.acquire().await?;
    let mut command = tokio::process::Command::new("ffmpeg");
    command
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(mkv)
        .args(["-an", "-r", &frame_rate.to_string(), "-fps_mode", "cfr", "-vf", &filter])
        .args(["-pix_fmt", "yuv420p", "-color_range", "tv"])
        .args(codec)
        .args(["-f", container.name()])
        .arg(&partial)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let result = browse_core::sys::no_window_tokio(&mut command).output().await;
    let _ = std::fs::remove_file(mkv);
    match result {
        Ok(out) if out.status.success() => {
            let committed = crate::files::commit(roots, &partial, output, operation);
            if committed.is_err() {
                let _ = std::fs::remove_file(&partial);
            }
            committed
        }
        Ok(out) => {
            let _ = std::fs::remove_file(&partial);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let tail: String = stderr.trim().chars().rev().take(2_000).collect::<Vec<_>>().into_iter().rev().collect();
            bail_user!("ffmpeg failed ({}): {tail}", out.status)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            bail_user!("could not run ffmpeg ({error}); record to .mkv instead")
        }
    }
}


#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use async_trait::async_trait;
    use browse_core::{
        Arg, BodyKind, CallOptions, CaptureDriver, ConsoleEvent, DragOutcome, DriverError, DriverResult, Eval,
        Frame as PageFrame, FrameId, Image, KeyEvent, Modifiers, NavigationId, NetworkEvent, NetworkOptions, PageEvent, PointerEvent,
        PointerStep, Realm, Receiver, RemoteRef, RequestId, Viewport, World,
    };
    use tokio::sync::broadcast;

    use super::*;

    /// A tab without a native screencast whose screenshots never answer.
    struct HungScreenshots;

    #[async_trait]
    impl CaptureDriver for HungScreenshots {
        async fn console(&self) -> DriverResult<Subscription<ConsoleEvent>> {
            Err(DriverError::Unsupported("console"))
        }
        async fn network(&self, _opts: NetworkOptions) -> DriverResult<Subscription<NetworkEvent>> {
            Err(DriverError::Unsupported("network"))
        }
        async fn body(&self, _request: &RequestId, _kind: BodyKind) -> DriverResult<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[async_trait]
    impl TabDriver for HungScreenshots {
        fn events(&self) -> broadcast::Receiver<PageEvent> {
            broadcast::channel(1).1
        }
        async fn frames(&self) -> DriverResult<Vec<PageFrame>> {
            Ok(Vec::new())
        }
        async fn navigate(&self, _url: &str, _referrer: Option<&str>) -> DriverResult<Option<NavigationId>> {
            Ok(None)
        }
        async fn reload(&self, _bypass_cache: bool) -> DriverResult<()> {
            Ok(())
        }
        async fn traverse_history(&self, _delta: i32) -> DriverResult<bool> {
            Ok(false)
        }
        async fn evaluate(&self, _realm: &Realm, _expression: &str, _opts: CallOptions) -> Eval {
            Err(DriverError::Unsupported("evaluate"))
        }
        async fn call(&self, _on: &Receiver, _function: &str, _args: &[Arg], _opts: CallOptions) -> Eval {
            Err(DriverError::Unsupported("call"))
        }
        async fn release(&self, _refs: Vec<RemoteRef>) {}
        async fn adopt(&self, _node: &RemoteRef, _world: World) -> DriverResult<RemoteRef> {
            Err(DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, _frame: &FrameId) -> DriverResult<RemoteRef> {
            Err(DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _node: &RemoteRef) -> DriverResult<Option<FrameId>> {
            Ok(None)
        }
        async fn set_files(&self, _input: &RemoteRef, _paths: &[PathBuf]) -> DriverResult<()> {
            Ok(())
        }
        async fn pointer(&self, _event: PointerEvent) -> DriverResult<()> {
            Ok(())
        }
        async fn key(&self, _event: KeyEvent) -> DriverResult<()> {
            Ok(())
        }
        async fn insert_text(&self, _text: &str) -> DriverResult<()> {
            Ok(())
        }
        async fn drag(&self, _from: (f64, f64), _to: (f64, f64), _steps: &[PointerStep], _modifiers: Modifiers) -> browse_core::DragDelivery {
            browse_core::DragDelivery::Acked(DragOutcome::Dropped)
        }
        async fn answer_dialog(&self, _accept: bool, _text: Option<&str>) -> DriverResult<()> {
            Ok(())
        }
        async fn viewport(&self) -> DriverResult<Viewport> {
            Err(DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _shot: Screenshot) -> DriverResult<Image> {
            std::future::pending().await
        }
        fn capture(&self) -> &dyn CaptureDriver {
            self
        }
    }

    struct Frames;

    impl FrameSink for Frames {
        fn frame(&mut self, _frame: Frame) {}
    }

    #[tokio::test]
    async fn stop_ends_the_fallback_while_a_screenshot_hangs() {
        let driver: Arc<dyn TabDriver> = Arc::new(HungScreenshots);
        let mut screencast = Screencast::start(driver.clone(), 10, 80, Arc::new(SyncMutex::new(Frames))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        screencast.stop().await;
        assert!(started.elapsed() < Duration::from_secs(1), "stop waited {} ms", started.elapsed().as_millis());
        assert_eq!(Arc::strong_count(&driver), 1, "the polling task let go of the driver");
    }
}
