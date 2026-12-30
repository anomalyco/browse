//! Protocol-agnostic browser driver contracts.
//!
//! Nothing in `browse-core` mentions CDP, WebDriver BiDi, or any specific browser engine. Protocol crates (such as
//! `browse-cdp` or `browse-bidi`) implement `BrowserDriver`, `TabDriver`, and `CaptureDriver`. The harness crates
//! (`browse-page`, `browse-capture`, `browse-script`, and the relay's tab/policy layer) program solely against
//! these traits.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

use crate::wire_error::{Delivery, SideEffect};
use crate::TabOptions;

// ---------------------------------------------------------------------------
// Opaque identifiers
// ---------------------------------------------------------------------------

macro_rules! id_type {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub Arc<str>);

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer).map(Self::from)
            }
        }

        impl $name {
            pub fn new(value: impl Into<Arc<str>>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(Arc::from(value))
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(Arc::from(value))
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_type!(TargetId);
id_type!(FrameId);
id_type!(NavigationId);
id_type!(RequestId);

/// Monotonic per-document identifier bumped by the driver on every cross-document commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct DocumentId(pub u64);

impl DocumentId {
    pub fn next() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Whether navigating from `current` to `next` only changes the URL fragment (same document).
pub fn is_fragment_change(current: &str, next: &str) -> bool {
    next.contains('#')
        && !current.is_empty()
        && current.split('#').next().unwrap_or("") == next.split('#').next().unwrap_or("")
}

/// Pre-order traversal of a frame map starting at `root`, visiting each frame's children in sorted id order.
pub fn order_frames<K, T, V>(
    frames: &std::collections::HashMap<K, T>,
    root: K,
    parent_of: impl Fn(&T) -> Option<&K>,
    extract: impl Fn(&T) -> V,
) -> Vec<V>
where
    K: Eq + std::hash::Hash + Ord + Clone,
{
    let mut out = Vec::new();
    let mut stack = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(entry) = frames.get(&id) {
            out.push(extract(entry));
            let mut children: Vec<K> = frames
                .iter()
                .filter(|(_, candidate)| parent_of(candidate) == Some(&id))
                .map(|(k, _)| k.clone())
                .collect();
            children.sort();
            children.reverse();
            stack.extend(children);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Typed errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    Closed,
    Crashed,
    Detached(String),
    BrowserDisconnected,
    /// Chrome detached the debugger from the tab and browse attached it again (another extension's frame in the
    /// page, say). The page stays, but the new attachment starts with nothing enabled, so events in between are lost.
    Reattached,
}

impl fmt::Display for CloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CloseReason::Closed => write!(f, "its tab closed or browse was detached from it"),
            CloseReason::Crashed => write!(f, "its tab crashed"),
            CloseReason::Detached(reason) => write!(f, "its tab went away ({reason})"),
            CloseReason::BrowserDisconnected => write!(f, "the browser disconnected"),
            CloseReason::Reattached => write!(
                f,
                "Chrome detached browse from its tab and browse attached again (often another extension's popup in the page), so anything after that was missed"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationErrorKind {
    Aborted,
    Blocked,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationError {
    pub kind: NavigationErrorKind,
    pub detail: String,
}

impl fmt::Display for NavigationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

/// Typed errors returned by every driver. The harness matches these variants rather than browser-specific strings.
#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("{0}")]
    Closed(CloseReason),
    #[error("the frame, execution world, or element handle no longer exists")]
    Stale,
    #[error("{0}")]
    Navigation(NavigationError),
    #[error("{0}")]
    Refused(String),
    #[error("{0} is not supported by this browser driver")]
    Unsupported(&'static str),
    #[error("timed out after {} ms", .0.as_millis())]
    Timeout(Duration),
    /// The browser stopped a running script (for example when its execution timeout expired).
    #[error("script execution was terminated")]
    Terminated,
    /// The browser has no dialog open to answer.
    #[error("no dialog is open")]
    NoDialog,
    /// Another extension's UI (e.g. a password manager or passkey prompt) blocks the debugger on this tab.
    #[error("{message}")]
    ProtectedUi { message: String, interrupted: bool },
    /// The browser refused to attach the debugger to the current page (e.g. a Chrome error or restricted page).
    #[error("{0}")]
    Unattachable(String),
    /// A command lost its connection or debugger mid-flight and may already have run.
    #[error("{message}")]
    Interrupted { message: String, reattached: bool },
    #[error("{0}")]
    Protocol(String),
}

impl DriverError {
    /// Whether this failure cut off a command mid-flight so the page may already have handled it.
    pub fn is_interrupted(&self) -> bool {
        matches!(self, Self::Interrupted { .. } | Self::ProtectedUi { interrupted: true, .. })
    }

    /// Whether this failure leaves delivery of a dispatched command uncertain (interrupted, timed out, or closed).
    pub fn is_uncertain_delivery(&self) -> bool {
        self.is_interrupted() || matches!(self, Self::Timeout(_) | Self::Terminated | Self::Closed(_))
    }

    /// Whether a command was cut off mid-flight and the debugger is already attached again, so a read-only
    /// or not-yet-dispatched step may safely run once more.
    pub fn is_reattached_interrupt(&self) -> bool {
        matches!(self, Self::Interrupted { reattached: true, .. })
    }

    /// Whether a failed page-attach or cold-init command may still be rescued by a top-level `navigate`
    /// (for example via the extension's `chrome.tabs.update` fallback or a reattached debugger).
    pub fn allows_navigate_rescue(&self) -> bool {
        matches!(
            self,
            Self::ProtectedUi { .. }
                | Self::Unattachable(_)
                | Self::Interrupted { .. }
                | Self::Closed(CloseReason::Detached(_))
        )
    }
}

pub type DriverResult<T> = std::result::Result<T, DriverError>;

impl<T> Delivery<T, DriverError> {
    /// Converts a single-command driver result into a typed Delivery, treating mid-flight interruptions,
    /// timeouts, and disconnects as uncertain once the command may have been dispatched.
    pub fn from_driver_result(result: DriverResult<T>, effect: SideEffect) -> Self {
        match result {
            Ok(value) => Self::Acked(value),
            Err(err) if err.is_uncertain_delivery() => Self::Uncertain { err, effect },
            Err(err) => Self::NotSent(err),
        }
    }
}

// ---------------------------------------------------------------------------
// Browser-level driver seam
// ---------------------------------------------------------------------------

/// Identifies a connected browser driver (`protocol × transport`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverInfo {
    pub id: String,
    pub name: String,
    pub protocol: String,
    pub transport: String,
    pub browser: String,
}

#[derive(Debug, Clone)]
pub enum BrowserEvent {
    TabOpened {
        target: TargetId,
        opener: Option<TargetId>,
        url: String,
        /// True when the user explicitly lent an existing tab (owned by the user, released without closing).
        lent: bool,
    },
    TabClosed {
        target: TargetId,
    },
    Disconnected,
}

/// Which source is authoritative for a directly driven tab's displayed URL.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UrlSource {
    /// `location.href` evaluated in the page's isolated world (default for standalone browsers).
    #[default]
    LocationHref,
    /// The driver's frame tree (`frames()` / `Page.frameNavigated`), for embedded hosts that
    /// rewrite or isolate document URLs; only `document.title` is taken from page evaluation.
    FrameTree,
}

/// Where a direct browser opens a new tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WindowPlacement {
    /// Browser's default window.
    #[default]
    Default,
    /// Open this tab in a new window of its own.
    NewWindow,
    /// Open this tab in the same window as an existing target.
    Beside(TargetId),
}

/// Browser-level control driver (`cdp+extension`, `cdp+ws`, `bidi+ws`, ...).
#[async_trait]
pub trait BrowserDriver: Send + Sync {
    fn info(&self) -> &DriverInfo;
    fn events(&self) -> broadcast::Receiver<BrowserEvent>;
    async fn open(&self, url: Option<&str>, opts: &TabOptions) -> DriverResult<TargetId>;
    /// Opens a new tab with explicit window placement (`NewWindow` or `Beside(target)`). Drivers without window
    /// placement accept `Default` via `open` and return `DriverError::Unsupported` for explicit placement.
    async fn open_placed(&self, url: Option<&str>, opts: &TabOptions, placement: &WindowPlacement) -> DriverResult<TargetId> {
        match placement {
            WindowPlacement::Default => self.open(url, opts).await,
            WindowPlacement::NewWindow | WindowPlacement::Beside(_) => Err(DriverError::Unsupported("window placement")),
        }
    }
    /// Returns each live top-level target's browser window id (opaque protocol string, e.g. WebDriver BiDi
    /// `clientWindow`). When `targets` is empty, returns all top-level targets the browser knows; when non-empty,
    /// filters to those targets.
    async fn target_windows(&self, _targets: &[TargetId]) -> DriverResult<HashMap<TargetId, String>> {
        Ok(HashMap::new())
    }
    async fn close(&self, target: &TargetId) -> DriverResult<()>;
    /// Releases a user-lent tab back to the user without closing it in the browser.
    async fn release(&self, _target: &TargetId) -> DriverResult<()> {
        Ok(())
    }
    /// Brings `target` to the front for a user-requested action (e.g. a waiting handoff).
    async fn focus(&self, _target: &TargetId) -> DriverResult<()> {
        Err(DriverError::Unsupported("focus"))
    }
    /// Attach to `target` and return a ready-to-use `TabDriver` (no separate init step).
    async fn attach(&self, target: &TargetId) -> DriverResult<Arc<dyn TabDriver>>;
    /// Ends the protocol session and closes the transport, leaving the browser's tabs alone. Idempotent and
    /// infallible: a browser that already went away has nothing left to end.
    async fn shutdown(&self) {}
    /// Quits the browser itself (one browse launched for itself), then ends the session. Drivers that can't quit the
    /// browser only end the session.
    async fn quit(&self) -> DriverResult<()> {
        self.shutdown().await;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Frames, lifecycle, and dialogs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub id: FrameId,
    pub parent: Option<FrameId>,
    pub url: String,
    pub name: String,
    pub document: DocumentId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadState {
    DomContentLoaded,
    Load,
    NetworkIdle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    BeforeUnload,
}

impl DialogKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DialogKind::Alert => "alert",
            DialogKind::Confirm => "confirm",
            DialogKind::Prompt => "prompt",
            DialogKind::BeforeUnload => "beforeunload",
        }
    }

    pub fn from_wire(value: &str) -> Self {
        match value {
            "confirm" => DialogKind::Confirm,
            "prompt" => DialogKind::Prompt,
            "beforeunload" => DialogKind::BeforeUnload,
            _ => DialogKind::Alert,
        }
    }
}

impl fmt::Display for DialogKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dialog {
    #[serde(rename = "type")]
    pub kind: DialogKind,
    pub message: String,
    #[serde(rename = "defaultPrompt", skip_serializing_if = "String::is_empty")]
    pub default_prompt: String,
    pub url: String,
}

/// One upload's arm of file chooser interception; disabling with it only acts while it is current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileChooserArm(pub u64);

/// A native file chooser that opened while interception was armed.
#[derive(Debug, Clone)]
pub struct FileChooser {
    pub frame: FrameId,
    /// The file input the chooser would have filled; None when the browser didn't name one.
    pub input: Option<RemoteRef>,
}

/// Normalized per-tab events emitted by a `TabDriver`.
#[derive(Debug, Clone)]
pub enum PageEvent {
    FrameAttached(Frame),
    /// Whole subtree detached; process swaps are invisible to the harness.
    FrameDetached(FrameId),
    NavigationStarted {
        frame: FrameId,
        navigation: Option<NavigationId>,
        url: String,
    },
    NavigationAborted {
        frame: FrameId,
    },
    Committed {
        frame: FrameId,
        document: DocumentId,
        navigation: Option<NavigationId>,
        url: String,
        name: String,
    },
    /// Same-document URL change (hash / pushState).
    UrlChanged {
        frame: FrameId,
        url: String,
    },
    Loaded {
        frame: FrameId,
        document: DocumentId,
        state: LoadState,
    },
    DialogOpened(Dialog),
    DialogClosed {
        accepted: bool,
    },
    PopupOpened {
        url: String,
    },
    /// Terminal event emitted once when the tab closes, crashes, or detaches.
    Closed(CloseReason),
}

// ---------------------------------------------------------------------------
// Script execution and remote object handles
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum World {
    Main,
    /// The driver's private isolated world for browse, created lazily per frame/document.
    Isolated,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Realm {
    pub frame: FrameId,
    pub world: World,
}

/// An opaque driver-issued reference to a remote JS object or DOM node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRef {
    pub frame: FrameId,
    pub world: World,
    pub document: DocumentId,
    token: Arc<str>,
}

impl RemoteRef {
    pub fn new(frame: FrameId, world: World, document: DocumentId, token: impl Into<Arc<str>>) -> Self {
        Self { frame, world, document, token: token.into() }
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

#[derive(Debug, Clone)]
pub enum Arg {
    Json(Value),
    Ref(RemoteRef),
    Undefined,
}

#[derive(Debug, Clone)]
pub enum Receiver {
    Global(Realm),
    Ref(RemoteRef),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Returns {
    /// Return JSON-serialisable values (`undefined` serialized as `Value::Null`).
    #[default]
    Json,
    /// Return a remote handle (`Evaluated::Node` / `Evaluated::Object`) or primitive JSON.
    Ref,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CallOptions {
    pub returns: Returns,
    pub await_promise: bool,
    pub user_activation: bool,
}

#[derive(Debug, Clone)]
pub enum Evaluated {
    Json(Value),
    Node(RemoteRef),
    Object(RemoteRef),
}

#[derive(Debug, Clone, Default)]
pub struct JsError {
    pub name: Option<String>,
    pub message: String,
    pub stack: Option<String>,
    pub thrown: Option<Value>,
    pub url: Option<String>,
    pub line: Option<i64>,
    pub column: Option<i64>,
    /// True when the engine rejected syntax at compile time (no code executed).
    pub is_compile_syntax_error: bool,
}

pub type Eval = std::result::Result<std::result::Result<Evaluated, Box<JsError>>, DriverError>;

// ---------------------------------------------------------------------------
// Input (pure DOM semantics; no platform virtual key codes or wire bitmasks)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers(pub u8);

impl Modifiers {
    pub const NONE: Modifiers = Modifiers(0);
    pub const ALT: Modifiers = Modifiers(1);
    pub const CONTROL: Modifiers = Modifiers(2);
    pub const META: Modifiers = Modifiers(4);
    pub const SHIFT: Modifiers = Modifiers(8);

    pub fn contains(self, other: Modifiers) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn insert(&mut self, other: Modifiers) {
        self.0 |= other.0;
    }

    pub fn remove(&mut self, other: Modifiers) {
        self.0 &= !other.0;
    }

    pub fn bits(self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    None,
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl MouseButton {
    pub fn as_str(self) -> &'static str {
        match self {
            MouseButton::None => "none",
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
            MouseButton::Back => "back",
            MouseButton::Forward => "forward",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "left" => Some(MouseButton::Left),
            "right" => Some(MouseButton::Right),
            "middle" => Some(MouseButton::Middle),
            "back" => Some(MouseButton::Back),
            "forward" => Some(MouseButton::Forward),
            "none" => Some(MouseButton::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum PointerEvent {
    Move { x: f64, y: f64, modifiers: Modifiers },
    Down { x: f64, y: f64, button: MouseButton, click_count: u32, modifiers: Modifiers },
    /// `click_count: 0` marks a cancelling release without clicking the target (e.g. reconciling a cancelled press or
    /// failed drag; negative coordinates release outside the viewport where the driver allows it).
    Up { x: f64, y: f64, button: MouseButton, click_count: u32, modifiers: Modifiers },
    Wheel { x: f64, y: f64, delta_x: f64, delta_y: f64, modifiers: Modifiers },
}

#[derive(Debug, Clone)]
pub struct KeyEvent {
    pub down: bool,
    pub key: String,
    pub code: String,
    pub text: String,
    pub modifiers: Modifiers,
    pub mac: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct PointerStep {
    pub x: f64,
    pub y: f64,
    pub delay_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragOutcome {
    Dropped,
    NotDraggable,
}

/// Outcome of [`TabDriver::drag`], separating delivery uncertainty from whether the primary mouse
/// button may still be pressed and need a reconciling release.
#[derive(Debug)]
pub enum DragDelivery {
    Acked(DragOutcome),
    NotSent(DriverError),
    Uncertain {
        err: DriverError,
        /// Whether the primary mouse button may still be held (e.g. a native press or release failed
        /// mid-flight). False for synthetic HTML5 drags and drags whose release already succeeded.
        button_may_be_held: bool,
    },
}

impl DragDelivery {
    /// Classifies a failed initial mouse press: uncertain failures may have left the button pressed.
    pub fn from_press_error(err: DriverError) -> Self {
        if err.is_uncertain_delivery() {
            Self::Uncertain { err, button_may_be_held: true }
        } else {
            Self::NotSent(err)
        }
    }

    pub fn into_delivery(self) -> Delivery<DragOutcome, DriverError> {
        match self {
            Self::Acked(outcome) => Delivery::Acked(outcome),
            Self::NotSent(err) => Delivery::NotSent(err),
            Self::Uncertain { err, .. } => Delivery::Uncertain { err, effect: SideEffect::Drag },
        }
    }

    pub fn into_result(self) -> DriverResult<DragOutcome> {
        self.into_delivery().into_result()
    }
}

// ---------------------------------------------------------------------------
// View, screenshots, and emulation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct Viewport {
    pub page_x: f64,
    pub page_y: f64,
    pub width: f64,
    pub height: f64,
    pub layout_width: Option<f64>,
    pub layout_height: Option<f64>,
    pub content_width: f64,
    pub content_height: f64,
    pub device_pixel_ratio: f64,
    /// Browser page zoom: device-independent pixels per CSS pixel, apart from the screen's scale. Screenshot clips
    /// are in device-independent pixels, so a zoomed page's CSS rects are multiplied by it.
    pub page_zoom: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

impl ImageFormat {
    pub fn name(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpeg",
            ImageFormat::Webp => "webp",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::Webp => "image/webp",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy)]
pub enum ScreenshotArea {
    Viewport,
    /// Clip rectangle in page CSS pixels; `beyond_viewport` indicates it extends past the current viewport.
    Clip { rect: Rect, beyond_viewport: bool },
}

#[derive(Debug, Clone, Copy)]
pub struct Screenshot {
    pub format: ImageFormat,
    pub quality: Option<i64>,
    pub area: ScreenshotArea,
    /// Image pixels per device pixel (1.0 = the browser's native resolution). Drivers that can't capture at another
    /// scale resample the image, returning PNG and saying so in `Image::note`.
    pub scale: f64,
}

#[derive(Debug, Clone)]
pub struct Image {
    pub bytes: Vec<u8>,
    pub format: ImageFormat,
    pub note: Option<String>,
}

/// How to print a page to PDF. Lengths are inches; `None` leaves the browser's default.
#[derive(Debug, Clone, Default)]
pub struct PdfOptions {
    pub landscape: bool,
    pub background: bool,
    pub scale: Option<f64>,
    /// Paper width and height.
    pub paper: Option<(f64, f64)>,
    /// Top, right, bottom, left.
    pub margins: Option<(f64, f64, f64, f64)>,
    /// Pages to print, like "1-3, 5".
    pub page_ranges: Option<String>,
    /// Use the page's CSS `@page` size over `paper`.
    pub prefer_css_page_size: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ViewportOverride {
    pub width: u64,
    pub height: u64,
    pub device_scale_factor: f64,
    pub mobile: bool,
}

#[derive(Debug, Clone)]
pub struct MediaFeature {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Default)]
pub struct MediaOverride {
    pub media: String,
    pub features: Vec<MediaFeature>,
}

#[derive(Debug, Clone, Copy)]
pub struct Geolocation {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
}

/// Per-operation emulation override. Drivers return `DriverError::Unsupported` for any variant their protocol lacks.
#[derive(Debug, Clone)]
pub enum Emulation {
    Viewport(Option<ViewportOverride>),
    Media(MediaOverride),
    UserAgent(Option<String>),
    Geolocation(Option<Geolocation>),
    Touch(Option<u32>),
    Offline(bool),
}

// ---------------------------------------------------------------------------
// Capture types & Subscription<T>
// ---------------------------------------------------------------------------

type CleanupFn = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;
type FlushFn = Box<dyn Fn() + Send + Sync>;

/// A live driver stream that cleanly stops the underlying browser subscription on `stop()` or `Drop`.
enum SubRx<T> {
    Unbounded(mpsc::UnboundedReceiver<T>),
    Bounded(mpsc::Receiver<T>),
}

pub struct Subscription<T> {
    rx: SubRx<T>,
    abort: Option<tokio::task::AbortHandle>,
    cleanup: Option<CleanupFn>,
    flush: Option<FlushFn>,
}

impl<T> Subscription<T> {
    pub fn new(
        rx: mpsc::UnboundedReceiver<T>,
        abort: Option<tokio::task::AbortHandle>,
        cleanup: Option<CleanupFn>,
    ) -> Self {
        Self { rx: SubRx::Unbounded(rx), abort, cleanup, flush: None }
    }

    /// Creates a subscription backed by a bounded channel so high-volume capture cannot grow unboundedly.
    pub fn bounded(
        rx: mpsc::Receiver<T>,
        abort: Option<tokio::task::AbortHandle>,
        cleanup: Option<CleanupFn>,
    ) -> Self {
        Self { rx: SubRx::Bounded(rx), abort, cleanup, flush: None }
    }

    /// Reports anything the driver is holding for late protocol data before a stop drains the stream.
    pub fn with_flush(mut self, flush: impl Fn() + Send + Sync + 'static) -> Self {
        self.flush = Some(Box::new(flush));
        self
    }

    /// Asks the driver to report held events. A driver without a flush hook does nothing.
    pub fn flush(&self) {
        if let Some(flush) = &self.flush {
            flush();
        }
    }

    pub async fn recv(&mut self) -> Option<T> {
        match &mut self.rx {
            SubRx::Unbounded(rx) => rx.recv().await,
            SubRx::Bounded(rx) => rx.recv().await,
        }
    }

    /// Takes an event without waiting. `None` means none is queued now.
    pub fn try_recv(&mut self) -> Option<T> {
        match &mut self.rx {
            SubRx::Unbounded(rx) => rx.try_recv().ok(),
            SubRx::Bounded(rx) => rx.try_recv().ok(),
        }
    }

    /// Stops the subscription and awaits its cleanup hook.
    /// Runs cleanup in a detached Tokio task when a runtime is active so cancelling the caller's
    /// `stop()` future cannot abort browser-side lease teardown.
    pub async fn stop(mut self) {
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        if let Some(cleanup) = self.cleanup.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let _ = handle.spawn(cleanup()).await;
            } else {
                cleanup().await;
            }
        }
    }
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        if let Some(cleanup) = self.cleanup.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(cleanup());
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConsoleEntry {
    pub kind: String,
    pub text: String,
    pub source: Option<String>,
    pub target: Option<String>,
    pub url: Option<String>,
    pub line: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum ConsoleEvent {
    Entry(ConsoleEntry),
    Closed(CloseReason),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NetworkOptions {
    /// `None` preserves an omitted caller preference so each driver applies its own default
    /// (`true` on Chrome/BiDi, metadata-only `false` on Firefox WebExtension).
    pub bodies: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    Request,
    Response,
}

#[derive(Debug, Clone)]
pub struct NetworkRequest {
    pub id: RequestId,
    pub redirect_of: Option<String>,
    pub frame: Option<FrameId>,
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub resource_type: String,
    pub post_data: Option<String>,
    pub has_body: bool,
}

#[derive(Debug, Clone)]
pub struct ResponseHead {
    pub status: i64,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub mime_type: Option<String>,
}

/// Coherent, protocol-neutral network lifecycle events (extra-info merging and child-target handoff live in the driver).
#[derive(Debug, Clone)]
pub enum NetworkEvent {
    Request(NetworkRequest),
    Response {
        id: RequestId,
        head: ResponseHead,
        /// True when the response has already committed (e.g. a document handed to a child process) and should
        /// complete rather than fail if capture stops before the trailing finish event arrives.
        committed: bool,
    },
    Finished {
        id: RequestId,
        body_size: usize,
        request_headers: Option<Vec<(String, String)>>,
        response_headers: Option<Vec<(String, String)>>,
    },
    Failed {
        id: RequestId,
        error: String,
        /// The headers the request went out with, when they differ from the ones `Request` reported (cookies added
        /// by the network stack, as for `Finished`).
        request_headers: Option<Vec<(String, String)>>,
    },
    Lagged(u64),
    Closed(CloseReason),
}

#[derive(Debug, Clone, Copy)]
pub struct ScreencastOptions {
    pub frame_rate: u32,
    pub quality: u32,
}

#[derive(Clone)]
pub struct ScreencastFrame {
    pub jpeg: Arc<Vec<u8>>,
    pub device_width: Option<f64>,
    pub device_height: Option<f64>,
    pub at: Instant,
    pub fallback: bool,
}

// ---------------------------------------------------------------------------
// Core TabDriver & CaptureDriver traits
// ---------------------------------------------------------------------------

/// A tab's network-quiet signal (`TabDriver::network_quiet`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetQuiet {
    /// No request younger than 1 s in flight, and none started or finished for the quiet window.
    pub quiet: bool,
    /// Requests younger than 1 s still in flight when it answered.
    pub inflight: u32,
    /// Time since a request last started or finished (or the document committed).
    pub since_last: Duration,
}

/// Whether `TabDriver::network_quiet` tells a driver that watches requests only for this signal to stop watching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetQuietDisarm {
    /// Keep watching the tab.
    Never,
    /// Stop watching once the query answers with no requests in flight.
    IfIdle,
    /// Stop watching unconditionally once the query answers, even while requests remain in flight.
    Always,
}

/// Protocol-agnostic control interface for one browser tab.
///
/// Drivers own their internal frame tree, document ids, isolated worlds, and session routing.
#[async_trait]
pub trait TabDriver: Send + Sync {
    /// Subscribe to normalized page events. On `RecvError::Lagged`, re-sync with `frames()`.
    fn events(&self) -> broadcast::Receiver<PageEvent>;

    /// Current frame tree snapshot (main frame first).
    async fn frames(&self) -> DriverResult<Vec<Frame>>;

    // --- Navigation ---

    /// Navigate the main frame. Returns `None` for same-document navigations (e.g. fragment change).
    ///
    /// Returns once the navigation has started; some protocols (WebDriver BiDi in Firefox) only answer when the
    /// response starts, so callers bound it with their own timeout. Commit and load arrive as `PageEvent`s.
    async fn navigate(&self, url: &str, referrer: Option<&str>) -> DriverResult<Option<NavigationId>>;
    /// Reload the main frame. Returns once the reload has started, not when it commits or loads.
    async fn reload(&self, bypass_cache: bool) -> DriverResult<()>;
    /// Step backward (`delta < 0`) or forward (`delta > 0`) in session history; `false` if no such entry exists.
    async fn traverse_history(&self, delta: i32) -> DriverResult<bool>;

    // --- Script & DOM refs ---

    async fn evaluate(&self, realm: &Realm, expression: &str, opts: CallOptions) -> Eval;
    async fn call(&self, on: &Receiver, function: &str, args: &[Arg], opts: CallOptions) -> Eval;
    /// Like [`Self::call`], with an optional budget for synchronous script execution. Drivers that can ask the JS
    /// engine to stop a runaway script do so and return [`DriverError::Terminated`] when it stops; others fall back
    /// to [`Self::call`] and rely on the caller's outer timeout and [`Self::interrupt`].
    async fn call_with_timeout(
        &self,
        on: &Receiver,
        function: &str,
        args: &[Arg],
        opts: CallOptions,
        _timeout: Option<Duration>,
    ) -> Eval {
        self.call(on, function, args, opts).await
    }
    async fn release(&self, refs: Vec<RemoteRef>);
    async fn adopt(&self, node: &RemoteRef, world: World) -> DriverResult<RemoteRef>;
    /// The `<iframe>` element owning `frame`, in its parent frame's `World::Isolated`.
    async fn frame_element(&self, frame: &FrameId) -> DriverResult<RemoteRef>;
    /// The child frame shown by an `<iframe>` element, if attached.
    async fn content_frame(&self, node: &RemoteRef) -> DriverResult<Option<FrameId>>;
    async fn set_files(&self, input: &RemoteRef, paths: &[PathBuf]) -> DriverResult<()>;
    /// Reserves the generation for the next arm of file chooser interception.
    fn prepare_file_chooser_interception(&self) -> FileChooserArm {
        FileChooserArm(0)
    }
    /// Enables interception for `arm` on the tab and every attached child frame.
    async fn arm_file_chooser_interception(&self, _arm: FileChooserArm) -> DriverResult<()> {
        Err(DriverError::Unsupported("file chooser interception"))
    }
    /// Disables interception for `arm`, unless a newer arm has replaced it.
    async fn disarm_file_chooser_interception(&self, _arm: FileChooserArm) {}
    /// The file chooser opened since interception was armed, waiting up to `timeout` for one.
    async fn take_file_chooser(&self, _timeout: Duration) -> DriverResult<Option<FileChooser>> {
        Err(DriverError::Unsupported("file chooser interception"))
    }

    // --- Input & dialogs ---

    /// Whether a hidden-tab pointer `Move` ack is flushed by a following `Down` (Chromium CDP).
    fn flushes_move_on_down(&self) -> bool { false }
    /// Ensures the browser's compositor hit-test table routes pointer input at `at` (main-frame viewport CSS pixels)
    /// to `frame` at `local` (frame-local client CSS pixels) before a press is sent, preserving held `modifiers`.
    /// Returns `Ok(true)` when it moved the pointer to `at` and confirmed `frame` received it near `local`, or
    /// `Ok(false)` when no sync is needed (main frame, same-process iframe, or drivers without OOPIF routing).
    async fn sync_hit_test(&self, _frame: &FrameId, _at: (f64, f64), _local: (f64, f64), _modifiers: Modifiers, _timeout: Duration) -> DriverResult<bool> {
        Ok(false)
    }
    /// Whether one `Down`/`Up` pair with a `click_count` of n makes all n clicks (Firefox over WebDriver BiDi, which
    /// only counts consecutive clicks within one command), instead of one pair per click.
    fn clicks_at_once(&self) -> bool { false }
    /// Whether keyboard events go through the browser's native input pipeline (so intermediate states like `"12."`
    /// or `"-"` on `<input type="number">` stay in the widget). False for the Firefox WebExtension, which assigns
    /// `input.value` synthetically and rejects sanitized intermediates.
    fn native_keyboard(&self) -> bool { true }
    async fn pointer(&self, event: PointerEvent) -> DriverResult<()>;
    async fn key(&self, event: KeyEvent) -> DriverResult<()>;
    async fn insert_text(&self, text: &str) -> DriverResult<()>;
    /// Performs a drag and reports delivery uncertainty and whether the primary button may still be held.
    async fn drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        steps: &[PointerStep],
        modifiers: Modifiers,
    ) -> DragDelivery;
    /// Like [`Self::drag`], when the caller just confirmed pointer arrival at `from` (for example via
    /// [`Self::sync_hit_test`]), so drivers may skip the redundant initial `Move` to `from`.
    async fn drag_from_current(&self, from: (f64, f64), to: (f64, f64), steps: &[PointerStep], modifiers: Modifiers) -> DragDelivery {
        self.drag(from, to, steps, modifiers).await
    }
    async fn answer_dialog(&self, accept: bool, text: Option<&str>) -> DriverResult<()>;
    /// Whether the driver reports native `alert`/`confirm`/`prompt` dialogs. One that doesn't (the Firefox
    /// WebExtension) can't see a dialog that blocks the page, so its calls into that page just time out.
    fn reports_dialogs(&self) -> bool { true }
    /// Counts the times the driver lost its attachment to the page and got it back (another extension's popup took
    /// the debugger). Handles from an earlier attachment may not name the same objects anymore, so callers caching
    /// them drop them when this changes.
    fn attachment(&self) -> u64 { 0 }

    // --- View ---

    async fn viewport(&self) -> DriverResult<Viewport>;
    async fn screenshot(&self, shot: Screenshot) -> DriverResult<Image>;

    // --- Per-operation optional methods ---

    async fn emulate(&self, _change: Emulation) -> DriverResult<()> {
        Err(DriverError::Unsupported("emulation"))
    }

    async fn interrupt(&self, _frame: Option<&FrameId>) -> DriverResult<()> {
        Err(DriverError::Unsupported("interrupt"))
    }

    /// The page printed as PDF bytes, as the browser's print would lay it out.
    async fn print_pdf(&self, _options: PdfOptions) -> DriverResult<Vec<u8>> {
        Err(DriverError::Unsupported("printing to PDF"))
    }

    /// Waits up to `max` for the tab's network to go quiet: no request younger than 1 s in flight (main frame,
    /// frames, scripts, fetch/XHR) and none started or finished for `quiet`. Answers at once when it already is;
    /// at `max`, answers with `quiet: false`. `Unsupported` when the driver can't tell (an older extension, or a
    /// document past the extension's watch window), so callers keep their own wait. `disarm`: whether a driver
    /// that watches requests only for this signal should stop watching once it answers.
    async fn network_quiet(&self, _quiet: Duration, _max: Duration, _disarm: NetQuietDisarm) -> DriverResult<NetQuiet> {
        Err(DriverError::Unsupported("network_quiet"))
    }

    /// Returns a view of this driver authorized to evict foreign extension UI under `budget`, or `None` when
    /// unsupported or refused (for example, a different tab or a read-only tab).
    fn with_eviction(&self, _budget: crate::EvictionBudget) -> Option<Arc<dyn TabDriver>> {
        None
    }

    fn capture(&self) -> &dyn CaptureDriver;
}

/// Returns an eviction-scoped view of `driver` when supported, otherwise clones `driver` unchanged.
pub fn scoped_driver(driver: &Arc<dyn TabDriver>, budget: crate::EvictionBudget) -> Arc<dyn TabDriver> {
    driver.with_eviction(budget).unwrap_or_else(|| driver.clone())
}

/// Live capture surface for a tab (console, network, optional native screencast).
#[async_trait]
pub trait CaptureDriver: Send + Sync {
    /// Page-world console messages and uncaught errors. Drivers filter out browse's isolated world where the
    /// protocol tells them apart (best effort: WebDriver BiDi attributes sandbox messages to the page).
    /// Whether network capture records request/response bodies when the caller omits `bodies`.
    fn default_network_bodies(&self) -> bool {
        true
    }
    async fn console(&self) -> DriverResult<Subscription<ConsoleEvent>>;
    async fn network(&self, opts: NetworkOptions) -> DriverResult<Subscription<NetworkEvent>>;
    async fn body(&self, request: &RequestId, kind: BodyKind) -> DriverResult<Option<Vec<u8>>>;
    fn screencast(&self) -> Option<&dyn Screencast> {
        None
    }
}

/// Optional native frame-streaming screencast; when `None`, the harness polls `TabDriver::screenshot`.
#[async_trait]
pub trait Screencast: Send + Sync {
    async fn start(&self, options: ScreencastOptions) -> DriverResult<Subscription<ScreencastFrame>>;
}

// ---------------------------------------------------------------------------
// Semantic policy decorator (works identically for every protocol)
// ---------------------------------------------------------------------------

/// Policy checked at the semantic `TabDriver` boundary (read-only tabs, origin allowlist, input held back while
/// the user is asked to act).
#[async_trait]
pub trait TabPolicy: Send + Sync {
    fn is_read_only(&self) -> bool {
        false
    }
    /// May run async checks (DNS for an allowlist's private-address rule).
    async fn check_navigation(&self, _url: &str) -> Result<(), String> {
        Ok(())
    }
    /// Checked for every write after the read-only check (`action`: "navigate", "pointer", "key", ...).
    fn check_input(&self, _action: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Wraps any `TabDriver` to enforce `TabPolicy` uniformly regardless of underlying protocol.
pub struct GuardedTabDriver {
    inner: Arc<dyn TabDriver>,
    policy: Arc<dyn TabPolicy>,
}

impl GuardedTabDriver {
    pub fn new(inner: Arc<dyn TabDriver>, policy: Arc<dyn TabPolicy>) -> Arc<Self> {
        Arc::new(Self { inner, policy })
    }

    fn check_write(&self, action: &str) -> DriverResult<()> {
        if self.policy.is_read_only() {
            return Err(DriverError::Refused(crate::read_only_refusal(action)));
        }
        self.policy.check_input(action).map_err(DriverError::Refused)
    }
}

macro_rules! guarded_tab_driver {
    (
        read { $(async fn $rname:ident(&self $(, $rarg:ident : $rty:ty)*) $(-> $rret:ty)?;)* }
        write { $($action:literal => async fn $wname:ident(&self $(, $warg:ident : $wty:ty)*) -> $wret:ty;)* }
        custom { $($custom:tt)* }
    ) => {
        #[async_trait]
        impl TabDriver for GuardedTabDriver {
            fn events(&self) -> broadcast::Receiver<PageEvent> { self.inner.events() }
            fn prepare_file_chooser_interception(&self) -> FileChooserArm { self.inner.prepare_file_chooser_interception() }
            fn flushes_move_on_down(&self) -> bool { self.inner.flushes_move_on_down() }
            fn clicks_at_once(&self) -> bool { self.inner.clicks_at_once() }
            fn native_keyboard(&self) -> bool { self.inner.native_keyboard() }
            fn reports_dialogs(&self) -> bool { self.inner.reports_dialogs() }
            fn attachment(&self) -> u64 { self.inner.attachment() }
            fn with_eviction(&self, budget: crate::EvictionBudget) -> Option<Arc<dyn TabDriver>> {
                if self.policy.is_read_only() {
                    return None;
                }
                let inner = self.inner.with_eviction(budget)?;
                let view: Arc<dyn TabDriver> = GuardedTabDriver::new(inner, self.policy.clone());
                Some(view)
            }
            fn capture(&self) -> &dyn CaptureDriver { self.inner.capture() }
            $(
                async fn $rname(&self $(, $rarg: $rty)*) $(-> $rret)? {
                    self.inner.$rname($($rarg),*).await
                }
            )*
            $(
                async fn $wname(&self $(, $warg: $wty)*) -> $wret {
                    self.check_write($action)?;
                    self.inner.$wname($($warg),*).await
                }
            )*
            $($custom)*
        }
    };
}

guarded_tab_driver! {
    read {
        async fn frames(&self) -> DriverResult<Vec<Frame>>;
        async fn evaluate(&self, realm: &Realm, expression: &str, opts: CallOptions) -> Eval;
        async fn call(&self, on: &Receiver, function: &str, args: &[Arg], opts: CallOptions) -> Eval;
        async fn call_with_timeout(&self, on: &Receiver, function: &str, args: &[Arg], opts: CallOptions, timeout: Option<Duration>) -> Eval;
        async fn release(&self, refs: Vec<RemoteRef>);
        async fn adopt(&self, node: &RemoteRef, world: World) -> DriverResult<RemoteRef>;
        async fn frame_element(&self, frame: &FrameId) -> DriverResult<RemoteRef>;
        async fn content_frame(&self, node: &RemoteRef) -> DriverResult<Option<FrameId>>;
        // Turning interception off is cleanup, never input: a read-only tab must still be able to do it.
        async fn disarm_file_chooser_interception(&self, arm: FileChooserArm);
        async fn viewport(&self) -> DriverResult<Viewport>;
        async fn screenshot(&self, shot: Screenshot) -> DriverResult<Image>;
        async fn interrupt(&self, frame: Option<&FrameId>) -> DriverResult<()>;
        async fn print_pdf(&self, options: PdfOptions) -> DriverResult<Vec<u8>>;
        async fn network_quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> DriverResult<NetQuiet>;
    }
    write {
        "reload"   => async fn reload(&self, bypass_cache: bool) -> DriverResult<()>;
        "navigate" => async fn traverse_history(&self, delta: i32) -> DriverResult<bool>;
        "upload"   => async fn set_files(&self, input: &RemoteRef, paths: &[PathBuf]) -> DriverResult<()>;
        "upload"   => async fn arm_file_chooser_interception(&self, arm: FileChooserArm) -> DriverResult<()>;
        "upload"   => async fn take_file_chooser(&self, timeout: Duration) -> DriverResult<Option<FileChooser>>;
        "pointer"  => async fn sync_hit_test(&self, frame: &FrameId, at: (f64, f64), local: (f64, f64), modifiers: Modifiers, timeout: Duration) -> DriverResult<bool>;
        "key"      => async fn key(&self, event: KeyEvent) -> DriverResult<()>;
        "type"     => async fn insert_text(&self, text: &str) -> DriverResult<()>;
        "dialog"   => async fn answer_dialog(&self, accept: bool, text: Option<&str>) -> DriverResult<()>;
    }
    custom {
        async fn navigate(&self, url: &str, referrer: Option<&str>) -> DriverResult<Option<NavigationId>> {
            self.check_write("navigate")?;
            if let Err(reason) = self.policy.check_navigation(url).await {
                return Err(DriverError::Refused(reason));
            }
            self.inner.navigate(url, referrer).await
        }

        async fn drag(
            &self,
            from: (f64, f64),
            to: (f64, f64),
            steps: &[PointerStep],
            modifiers: Modifiers,
        ) -> DragDelivery {
            if let Err(err) = self.check_write("drag") {
                return DragDelivery::NotSent(err);
            }
            self.inner.drag(from, to, steps, modifiers).await
        }

        async fn drag_from_current(&self, from: (f64, f64), to: (f64, f64), steps: &[PointerStep], modifiers: Modifiers) -> DragDelivery {
            if let Err(err) = self.check_write("drag") {
                return DragDelivery::NotSent(err);
            }
            self.inner.drag_from_current(from, to, steps, modifiers).await
        }

        async fn pointer(&self, event: PointerEvent) -> DriverResult<()> {
            if !matches!(event, PointerEvent::Wheel { .. }) {
                self.check_write("pointer")?;
            }
            self.inner.pointer(event).await
        }

        /// Media emulation only changes how the page renders for reading, so read-only tabs may still use it.
        async fn emulate(&self, change: Emulation) -> DriverResult<()> {
            if !matches!(change, Emulation::Media(_)) {
                self.check_write("emulate")?;
            }
            self.inner.emulate(change).await
        }
    }
}
