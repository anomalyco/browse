//! Protocol-agnostic per-tab page model built directly on `browse_core::TabDriver`.
//!
//! Tracks the driver's normalized frame tree and `DocumentId`s, caches browse's `helpers.js` / Playwright
//! `InjectedScript` inside each frame's `World::Isolated`, manages blocking JS dialogs, and collects transient
//! `RemoteRef`s for release at the end of a tool call.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use browse_core::{
    Arg as DriverArg, CallOptions, Dialog, DialogKind, DocumentId, DriverError, DriverResult, Evaluated, Frame,
    FrameId, JsError, LoadState, NavigationId, PageEvent, Realm, Receiver, RemoteRef, Returns, TabDriver, TabId,
    ToolContext, World,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::scripts;

/// How long browse waits for a dialog it answers itself to close before treating the page as paused.
pub(crate) const AUTO_DIALOG_CLOSE: Duration = Duration::from_secs(2);

const MAX_EVENTS: usize = 200;
const MAX_REPLACED: usize = 32;

/// Marker error indicating a frame, world, or handle was invalidated by a navigation or re-render.
#[derive(Debug)]
pub struct StaleContext;

impl std::fmt::Display for StaleContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "The page navigated or re-rendered while browse was using it; try again")
    }
}

impl std::error::Error for StaleContext {}

/// Marker error indicating a frame or iframe document is unavailable (removed, navigated away, or still loading).
#[derive(Debug)]
pub(crate) struct FrameUnavailable(pub &'static str);

impl std::fmt::Display for FrameUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for FrameUnavailable {}

#[derive(Debug, Clone)]
pub struct FrameInfo {
    pub id: String,
    pub parent: Option<String>,
    pub url: String,
    pub name: String,
    pub navigation: Option<NavigationId>,
    pub lifecycle: HashSet<LoadState>,
    /// Matches the driver's `DocumentId` for this frame; bumped on every cross-document commit.
    pub generation: u64,
    pub committed_at: Option<std::time::Instant>,
}

#[derive(Debug, Clone)]
struct WorldCache {
    helpers: RemoteRef,
    injected: bool,
    document: DocumentId,
    /// The driver's attachment the helpers were made in; after a reattach they may name another object.
    attachment: u64,
}

/// An element handle in browse's isolated world of a frame.
#[derive(Debug, Clone)]
pub struct Element {
    pub frame: String,
    pub handle: RemoteRef,
}

/// A frame-local point mapped into main-frame viewport CSS coordinates, alongside its frame's `(0, 0)` origin and the
/// enclosing iframe elements walked in the same pass.
pub(crate) struct PageOffset {
    pub point: crate::human::Point,
    pub origin: crate::human::Point,
    pub chain: Vec<(Element, crate::human::Point)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogPolicy {
    Manual,
    Accept,
    Dismiss,
}

#[derive(Debug, Clone)]
pub enum TabEvent {
    Navigated { url: String, same_document: bool },
    NavigationStarted { url: String },
    Dialog(Dialog),
    DialogClosed { accepted: bool, auto: bool },
    Popup { url: String },
    Crashed,
}

#[derive(Default)]
struct TabState {
    main_frame: String,
    frames: HashMap<String, FrameInfo>,
    worlds: HashMap<String, WorldCache>,
    frame_seq: HashMap<String, u32>,
    next_seq: u32,
    dialog: Option<Dialog>,
    dialog_policy: Option<DialogPolicy>,
    auto_prompt_text: Option<String>,
    /// The open dialog is being answered by the auto policy (or as a beforeunload); its close is the policy's even
    /// when the browser reports the close before it answers the command (as Firefox does).
    answering_auto: bool,
    /// Bumped for every dialog that opens, so answering one never clears the next.
    dialog_seq: u64,
    /// How many dialog closes the browser reported: the next one is for dialog `close_events + 1`.
    close_events: u64,
    events: Vec<(u64, TabEvent)>,
    seq: u64,
    platform: Option<String>,
    pending_navigation: Option<String>,
    /// Recent main-frame commits as (replaced navigation, new navigation), oldest first, so a wait for a navigation
    /// can follow a script redirect (`location.replace()` while loading) that committed in its place.
    replaced: Vec<(NavigationId, NavigationId)>,
    media: MediaEmulation,
    transient: Vec<RemoteRef>,
    closed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct MediaEmulation {
    pub media: String,
    pub features: std::collections::BTreeMap<String, String>,
}

struct Shared {
    tab: TabId,
    driver: Arc<dyn TabDriver>,
    state: Mutex<TabState>,
    changed: watch::Sender<u64>,
    dialog_open: watch::Sender<bool>,
}

struct PumpGuard(tokio::task::JoinHandle<()>);

impl Drop for PumpGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Transient remote-object handles owned by one per-call `TabPage` view, so one tool call's `release()` cannot free
/// handles a concurrent call on the same tab is still using. Handles still held when the view drops (cancellation,
/// early error, or a dialog/pending navigation deferring `release()`) move to `Shared` for the next `release()`.
struct TransientScope {
    shared: Arc<Shared>,
    handles: Mutex<Vec<RemoteRef>>,
}

impl Drop for TransientScope {
    fn drop(&mut self) {
        let handles = std::mem::take(self.handles.get_mut().unwrap_or_else(|e| e.into_inner()));
        if !handles.is_empty()
            && let Ok(mut state) = self.shared.state.lock()
            && !state.closed
        {
            state.transient.extend(handles);
        }
    }
}

pub struct TabPage {
    shared: Arc<Shared>,
    /// Driver used for caller-driven calls (scoped on `with_eviction` views; `shared.driver` stays unscoped for the
    /// background event pump and handle releases).
    driver: Arc<dyn TabDriver>,
    world_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes input on the tab and holds the pointer's human-input state.
    pub input: Arc<tokio::sync::Mutex<crate::human::InputState>>,
    /// Serializes uploads that click a file chooser, so they don't fight over interception.
    pub file_chooser: Arc<tokio::sync::Mutex<()>>,
    /// The main document a snapshot last settled on (settle.rs): later snapshots of it don't wait again.
    pub(crate) settled: Arc<Mutex<Option<u64>>>,
    /// The main document generation that already attempted the one-shot extended hidden-shell wake.
    pub(crate) hidden_wake_attempted: Arc<Mutex<Option<u64>>>,
    transient: Arc<TransientScope>,
    pump: Arc<PumpGuard>,
}

/// Told when a call to a tab whose driver can't see native dialogs (the Firefox WebExtension) timed out.
pub const UNSEEN_DIALOG: &str = "A native alert, confirm or prompt may be blocking the page: the Firefox WebExtension driver can't see or answer it, and the page stays stuck until it closes. Ask the user to dismiss it in Firefox, or close the tab (tabs close) and open a new one. For pages that open dialogs, connect Firefox over WebDriver BiDi (browse firefox).";

/// `UNSEEN_DIALOG` when the `tab` argument names a tab whose driver doesn't report dialogs.
async fn unseen_dialog(ctx: &ToolContext, tab: Option<&Value>) -> Option<&'static str> {
    let tab = ctx.browser.resolve_tab(tab?).ok()?;
    let driver = tokio::time::timeout(Duration::from_secs(2), ctx.browser.tab_driver(tab)).await.ok()?.ok()?;
    (!driver.reports_dialogs()).then_some(UNSEEN_DIALOG)
}

/// The error text of a failed tool call, with `UNSEEN_DIALOG` added to a driver timeout on such a tab.
pub async fn call_error(ctx: &ToolContext, tab: Option<&Value>, error: anyhow::Error) -> String {
    let timed_out = error.chain().any(|e| matches!(e.downcast_ref::<DriverError>(), Some(DriverError::Timeout(_))));
    match if timed_out { unseen_dialog(ctx, tab).await } else { None } {
        Some(hint) => format!("{error}. {hint}"),
        None => error.to_string(),
    }
}

/// The error text of a tool call that outlived its overall `limit`.
pub async fn overall_timeout(ctx: &ToolContext, tab: Option<&Value>, name: &str, limit: Duration) -> String {
    let cause = match unseen_dialog(ctx, tab).await {
        Some(hint) => format!("the page stopped answering. {hint}"),
        None => "the browser stopped answering (the relay or extension may be restarting). Try again; if it keeps happening, check the tab".into(),
    };
    format!("{name} did not finish within {} s: {cause}", limit.as_secs())
}

pub fn driver_error(error: DriverError) -> anyhow::Error {
    match error {
        DriverError::Stale => anyhow::Error::new(StaleContext),
        DriverError::Closed(reason) => {
            let message = format!(
                "The tab closed, or browse lost its connection to it, while the command ran ({reason}); check the tab list and try again"
            );
            anyhow::Error::new(DriverError::Closed(reason)).context(message)
        }
        other => anyhow::Error::new(other),
    }
}

pub fn is_stale(error: &anyhow::Error) -> bool {
    error.chain().any(|e| {
        e.downcast_ref::<StaleContext>().is_some()
            || matches!(e.downcast_ref::<DriverError>(), Some(DriverError::Stale))
    })
}

pub(crate) fn is_reattached_interrupt(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.downcast_ref::<DriverError>().is_some_and(DriverError::is_reattached_interrupt))
}

impl TabPage {
    pub async fn attach(tab: TabId, driver: Arc<dyn TabDriver>) -> Result<Arc<TabPage>> {
        Self::attach_with_eviction(tab, driver, None).await
    }

    /// Attaches a plain (unscoped) `TabPage`, using `eviction` only for the initial `frames()` probe so callers can
    /// safely cache the returned `TabPage` without retaining eviction authorization.
    pub async fn attach_with_eviction(
        tab: TabId,
        driver: Arc<dyn TabDriver>,
        eviction: Option<&browse_core::EvictionBudget>,
    ) -> Result<Arc<TabPage>> {
        let events = driver.events();
        let (changed, _) = watch::channel(0u64);
        let (dialog_open, _) = watch::channel(false);
        let shared = Arc::new(Shared {
            tab,
            driver: driver.clone(),
            state: Mutex::new(TabState::default()),
            changed,
            dialog_open,
        });
        let pump = tokio::spawn(pump(shared.clone(), events));
        let page = Arc::new(TabPage {
            shared: shared.clone(),
            driver: driver.clone(),
            world_lock: Arc::new(tokio::sync::Mutex::new(())),
            input: Arc::new(tokio::sync::Mutex::new(crate::human::InputState::default())),
            file_chooser: Arc::new(tokio::sync::Mutex::new(())),
            settled: Arc::new(Mutex::new(None)),
            hidden_wake_attempted: Arc::new(Mutex::new(None)),
            transient: Arc::new(TransientScope { shared: shared.clone(), handles: Mutex::new(Vec::new()) }),
            pump: Arc::new(PumpGuard(pump)),
        });
        let probe = match eviction {
            Some(budget) => browse_core::scoped_driver(&driver, budget.clone()),
            None => driver,
        };
        let frames = probe.frames().await.map_err(driver_error)?;
        shared.sync_frames(&frames);
        Ok(page)
    }

    /// Returns a per-call view of this `TabPage` with its own transient-handle scope, sharing locks, state, driver,
    /// and the event pump with `self` (dropping the view never aborts the pump).
    pub(crate) fn scoped(self: &Arc<Self>) -> Arc<TabPage> {
        Arc::new(TabPage {
            shared: self.shared.clone(),
            driver: self.driver.clone(),
            world_lock: self.world_lock.clone(),
            input: self.input.clone(),
            file_chooser: self.file_chooser.clone(),
            settled: self.settled.clone(),
            hidden_wake_attempted: self.hidden_wake_attempted.clone(),
            transient: Arc::new(TransientScope { shared: self.shared.clone(), handles: Mutex::new(Vec::new()) }),
            pump: self.pump.clone(),
        })
    }

    /// Returns a view of this `TabPage` whose caller-driven calls carry `budget`, sharing locks, state, the caller's
    /// transient-handle scope, and the event pump with `self` (dropping the view never aborts the pump).
    pub fn with_eviction(self: &Arc<Self>, budget: browse_core::EvictionBudget) -> Arc<TabPage> {
        let Some(driver) = self.shared.driver.with_eviction(budget) else {
            return self.clone();
        };
        Arc::new(TabPage {
            shared: self.shared.clone(),
            driver,
            world_lock: self.world_lock.clone(),
            input: self.input.clone(),
            file_chooser: self.file_chooser.clone(),
            settled: self.settled.clone(),
            hidden_wake_attempted: self.hidden_wake_attempted.clone(),
            transient: self.transient.clone(),
            pump: self.pump.clone(),
        })
    }

    pub fn tab(&self) -> TabId {
        self.shared.tab
    }

    pub fn driver(&self) -> &Arc<dyn TabDriver> {
        &self.driver
    }

    pub fn alive(&self) -> bool {
        !self.pump.0.is_finished() && !self.shared.state.lock().unwrap().closed
    }

    /// Changes each time another extension's popup took the debugger and browse attached again.
    pub fn attachment(&self) -> u64 {
        self.shared.driver.attachment()
    }

    pub fn main_frame(&self) -> String {
        self.shared.state.lock().unwrap().main_frame.clone()
    }

    /// Reads the driver's frames again, for when a frame the page knew went stale (the debugger was attached again,
    /// or events were missed).
    pub async fn refresh_frames(&self) -> Result<()> {
        let frames = self.driver.frames().await.map_err(driver_error)?;
        self.shared.sync_frames(&frames);
        Ok(())
    }

    pub fn frame(&self, id: &str) -> Option<FrameInfo> {
        self.shared.state.lock().unwrap().frames.get(id).cloned()
    }

    pub fn frames(&self) -> Vec<FrameInfo> {
        let state = self.shared.state.lock().unwrap();
        browse_core::order_frames(&state.frames, state.main_frame.clone(), |f| f.parent.as_ref(), Clone::clone)
    }

    pub fn main_url(&self) -> String {
        let state = self.shared.state.lock().unwrap();
        state
            .frames
            .get(&state.main_frame)
            .map(|f| f.url.clone())
            .unwrap_or_default()
    }

    pub fn frame_seq(&self, frame: &str) -> u32 {
        let mut state = self.shared.state.lock().unwrap();
        if state.main_frame == frame {
            return 0;
        }
        if let Some(seq) = state.frame_seq.get(frame) {
            return *seq;
        }
        state.next_seq += 1;
        let seq = state.next_seq;
        state.frame_seq.insert(frame.to_string(), seq);
        seq
    }

    pub fn frame_by_seq(&self, seq: u32) -> Option<String> {
        let state = self.shared.state.lock().unwrap();
        if seq == 0 {
            return Some(state.main_frame.clone());
        }
        state
            .frame_seq
            .iter()
            .find(|(_, s)| **s == seq)
            .map(|(f, _)| f.clone())
    }

    // Events, dialogs and waiting.

    pub fn event_seq(&self) -> u64 {
        self.shared.state.lock().unwrap().seq
    }

    pub fn events_since(&self, seq: u64) -> Vec<TabEvent> {
        let state = self.shared.state.lock().unwrap();
        state
            .events
            .iter()
            .filter(|(s, _)| *s > seq)
            .map(|(_, e)| e.clone())
            .collect()
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.changed.subscribe()
    }

    pub fn dialog(&self) -> Option<Dialog> {
        self.shared.state.lock().unwrap().dialog.clone()
    }

    pub fn blocking_dialog(&self) -> Option<Dialog> {
        let state = self.shared.state.lock().unwrap();
        let dialog = state.dialog.clone()?;
        (state.dialog_policy.is_none() && dialog.kind != DialogKind::BeforeUnload).then_some(dialog)
    }

    pub fn set_dialog_policy(&self, policy: Option<DialogPolicy>, prompt_text: Option<String>) {
        let mut state = self.shared.state.lock().unwrap();
        state.dialog_policy = policy;
        state.auto_prompt_text = prompt_text;
    }

    pub fn dialog_policy(&self) -> Option<DialogPolicy> {
        self.shared.state.lock().unwrap().dialog_policy
    }

    fn dialog_error(dialog: &Dialog) -> anyhow::Error {
        let article = if dialog.kind.as_str().starts_with(['a', 'e', 'i', 'o', 'u']) {
            "An"
        } else {
            "A"
        };
        anyhow!(
            "{article} {} dialog is open: {:?}. The page is paused until it is answered: call dialog with action \"accept\" or \"dismiss\".",
            dialog.kind,
            truncate(&dialog.message, 200)
        )
    }

    /// Fails while a dialog is open. One browse answers itself (an auto policy, a beforeunload) is given time to
    /// close first: it is not the caller's to answer.
    pub async fn ensure_no_dialog(&self) -> Result<()> {
        if self.dialog().is_some() && self.blocking_dialog().is_none() {
            self.wait_until(AUTO_DIALOG_CLOSE, Duration::from_millis(25), |page| page.dialog().is_none()).await;
        }
        match self.dialog() {
            Some(dialog) => Err(Self::dialog_error(&dialog)),
            None => Ok(()),
        }
    }

    pub async fn dialog_opened(&self) {
        let mut rx = self.shared.dialog_open.subscribe();
        let _ = rx.wait_for(|open| *open).await;
    }

    /// Resolves once a dialog opens that pauses the page for the caller. One browse answers itself (an auto policy,
    /// a beforeunload) is not the caller's to answer and closes on its own: wait for that and keep going. A dialog
    /// the caller must answer pauses the page; so does one that never closes.
    pub async fn dialog_pauses(&self) {
        loop {
            self.dialog_opened().await;
            if self.blocking_dialog().is_some() {
                return;
            }
            if !self.wait_until(AUTO_DIALOG_CLOSE, Duration::from_millis(25), |page| page.dialog().is_none()).await {
                return;
            }
        }
    }

    pub async fn guard_dialog<T, F>(&self, fut: F) -> Result<T>
    where
        F: Future<Output = DriverResult<T>>,
    {
        self.ensure_no_dialog().await?;
        tokio::select! {
            result = fut => result.map_err(driver_error),
            _ = self.dialog_pauses() => Err(Self::dialog_error(&self.dialog().unwrap_or(Dialog {
                kind: DialogKind::Alert,
                message: String::new(),
                default_prompt: String::new(),
                url: String::new(),
            }))),
        }
    }

    pub async fn handle_dialog(&self, accept: bool, prompt_text: Option<&str>) -> Result<Dialog> {
        let (dialog, seq) = {
            let state = self.shared.state.lock().unwrap();
            (state.dialog.clone(), state.dialog_seq)
        };
        let dialog = match dialog {
            Some(dialog) => dialog,
            None if !self.shared.driver.reports_dialogs() => bail!(
                "browse can't tell whether a dialog is open on this tab: the Firefox WebExtension driver can't see or answer native alert, confirm or prompt dialogs. If calls to this page time out, one may be open: ask the user to dismiss it in Firefox, or close the tab (tabs close) and open a new one. For pages that open dialogs, connect Firefox over WebDriver BiDi (browse firefox)."
            ),
            None => bail!("No dialog is open on this tab."),
        };
        match self.driver.answer_dialog(accept, prompt_text).await {
            Ok(()) => {}
            Err(DriverError::NoDialog) => {
                self.shared.vanished(seq);
                bail!("No dialog was left to answer: the {} dialog ({:?}) had already closed in the browser. The tab is no longer paused.", dialog.kind.as_str(), dialog.message);
            }
            Err(error) => return Err(driver_error(error)),
        }
        // The page may already have opened its next dialog (Firefox answers only once the script went on): that one
        // stays open.
        self.shared.answered(seq, accept, false);
        Ok(dialog)
    }

    pub async fn wait_until<F>(&self, timeout: Duration, poll: Duration, mut check: F) -> bool
    where
        F: FnMut(&TabPage) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = self.subscribe();
        loop {
            if check(self) {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = poll.min(deadline - now);
            let _ = tokio::time::timeout(wait, rx.changed()).await;
        }
    }

    /// Whether `element`'s frame went on to another document (it navigated or re-rendered) or is gone, waiting up to
    /// `timeout` for the browser to report it.
    pub async fn document_changed(&self, element: &Element, timeout: Duration) -> bool {
        let document = element.handle.document;
        let changed = |page: &TabPage| page.frame(&element.frame).is_none_or(|frame| DocumentId(frame.generation) != document);
        self.wait_until(timeout, Duration::from_millis(50), changed).await
    }

    pub fn pending_navigation(&self) -> Option<String> {
        self.shared.state.lock().unwrap().pending_navigation.clone()
    }

    /// The main-frame navigation that took the place of `navigation`: itself, or the last of the navigations that
    /// committed after it, one replacing the next (a page redirecting by script while it was still loading).
    pub fn latest_navigation(&self, navigation: &NavigationId) -> NavigationId {
        let state = self.shared.state.lock().unwrap();
        let mut current = navigation;
        for (old, new) in &state.replaced {
            if old == current {
                current = new;
            }
        }
        current.clone()
    }

    pub fn lifecycle_has(&self, frame: &str, state: LoadState) -> bool {
        self.frame(frame)
            .map(|f| f.lifecycle.contains(&state))
            .unwrap_or(false)
    }

    pub fn track_transient(&self, handle: RemoteRef) {
        self.transient.handles.lock().unwrap().push(handle);
    }

    // Isolated worlds and helpers.

    async fn helpers(&self, frame: &str) -> Result<RemoteRef> {
        if let Some(cached) = self.cached_helpers(frame) {
            return Ok(cached);
        }
        let _guard = self.world_lock.lock().await;
        if let Some(cached) = self.cached_helpers(frame) {
            return Ok(cached);
        }
        let info = self
            .frame(frame)
            .ok_or_else(|| anyhow::Error::new(FrameUnavailable("The frame is gone (it navigated away or was removed).")))?;
        let realm = Realm { frame: FrameId::from(frame), world: World::Isolated };
        let attachment = self.shared.driver.attachment();
        let eval_res = tokio::time::timeout(
            Duration::from_secs(10),
            self.guard_dialog(self.driver.evaluate(
                &realm,
                scripts::helpers(),
                CallOptions { returns: Returns::Ref, await_promise: false, user_activation: false },
            )),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "The page did not answer within 10 s while browse set up its helpers (it may be busy or still navigating)"
            )
        })??;
        let helpers = match eval_res {
            Err(err) => bail!("browse could not set up its page helpers: {}", err.message),
            Ok(Evaluated::Object(handle) | Evaluated::Node(handle)) => handle,
            Ok(Evaluated::Json(_)) => bail!("browse could not set up its page helpers in the frame"),
        };
        let mut state = self.shared.state.lock().unwrap();
        let current = state.frames.get(frame).map(|f| f.generation);
        if current != Some(info.generation) {
            return Err(anyhow::Error::new(StaleContext));
        }
        state.worlds.insert(
            frame.to_string(),
            WorldCache {
                helpers: helpers.clone(),
                injected: false,
                document: DocumentId(info.generation),
                attachment,
            },
        );
        Ok(helpers)
    }

    fn cached_helpers(&self, frame: &str) -> Option<RemoteRef> {
        let attachment = self.shared.driver.attachment();
        let state = self.shared.state.lock().unwrap();
        let info = state.frames.get(frame)?;
        let world = state.worlds.get(frame)?;
        // Another extension's popup took the debugger since: the helpers went with the old attachment.
        if world.document.0 != info.generation || world.attachment != attachment {
            return None;
        }
        Some(world.helpers.clone())
    }

    pub fn forget_world(&self, frame: &str, document: DocumentId) {
        let mut state = self.shared.state.lock().unwrap();
        if state.worlds.get(frame).map(|w| w.document) == Some(document) {
            state.worlds.remove(frame);
        }
    }

    async fn ensure_injected(&self, frame: &str) -> Result<RemoteRef> {
        let helpers = self.helpers(frame).await?;
        let injected = self
            .shared
            .state
            .lock()
            .unwrap()
            .worlds
            .get(frame)
            .map(|w| w.injected && w.document == helpers.document)
            .unwrap_or(false);
        if injected {
            return Ok(helpers);
        }
        let seq = self.frame_seq(frame);
        let result = self
            .guard_dialog(self.driver.call(
                &Receiver::Ref(helpers.clone()),
                &scripts::install_injected(seq),
                &[],
                CallOptions { returns: Returns::Json, await_promise: false, user_activation: false },
            ))
            .await;
        let eval_res = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                if is_stale(&error) {
                    self.forget_world(frame, helpers.document);
                }
                return Err(error);
            }
        };
        if let Err(err) = eval_res {
            bail!("browse could not load its selector engine: {}", err.message);
        }
        if let Some(w) = self.shared.state.lock().unwrap().worlds.get_mut(frame)
            && w.document == helpers.document
        {
            w.injected = true;
        }
        Ok(helpers)
    }

    /// Calls a custom function bound to the frame's helpers object (`this`), retrying on stale context.
    pub async fn call_helpers_fn(
        &self,
        frame: &str,
        declaration: &str,
        args: &[DriverArg],
        await_promise: bool,
        injected: bool,
    ) -> Result<Value> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let helpers = if injected {
                self.ensure_injected(frame).await?
            } else {
                self.helpers(frame).await?
            };
            let result = self
                .guard_dialog(self.driver.call(
                    &Receiver::Ref(helpers.clone()),
                    declaration,
                    args,
                    CallOptions { returns: Returns::Json, await_promise, user_activation: false },
                ))
                .await;
            match result {
                Err(error) if is_stale(&error) && attempt < 3 => {
                    self.forget_world(frame, helpers.document);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => return Err(error),
                Ok(Err(err)) => bail!("{}", err.message),
                Ok(Ok(Evaluated::Json(value))) => return Ok(value),
                Ok(Ok(_)) => return Ok(Value::Null),
            }
        }
    }

    pub(crate) async fn call_driver(
        &self,
        receiver: &Receiver,
        declaration: &str,
        args: &[DriverArg],
        opts: CallOptions,
    ) -> Result<std::result::Result<Evaluated, Box<JsError>>> {
        self.guard_dialog(self.driver.call(receiver, declaration, args, opts))
            .await
    }

    pub(crate) async fn call_driver_with_timeout(
        &self,
        receiver: &Receiver,
        declaration: &str,
        args: &[DriverArg],
        opts: CallOptions,
        timeout: Option<Duration>,
    ) -> Result<std::result::Result<Evaluated, Box<JsError>>> {
        let entered = tokio::time::Instant::now();
        self.guard_dialog(async {
            // `guard_dialog` awaits auto-dialog closure before polling this future; recompute the
            // remaining budget so grace polling cannot dispatch user code after expiry or with a
            // stale timeout.
            let remaining = match timeout {
                Some(budget) => {
                    let left = budget.saturating_sub(entered.elapsed());
                    if left.is_zero() {
                        return Err(DriverError::Timeout(budget));
                    }
                    Some(left)
                }
                None => None,
            };
            self.driver.call_with_timeout(receiver, declaration, args, opts, remaining).await
        })
        .await
    }

    pub async fn call(
        &self,
        frame: &str,
        method: &str,
        args: Vec<Arg>,
        by_value: bool,
        injected: bool,
    ) -> Result<Evaluated> {
        let has_handles = args.iter().any(|a| matches!(a, Arg::Element(_)));
        let mut attempt = 0;
        loop {
            attempt += 1;
            let helpers = if injected {
                self.ensure_injected(frame).await?
            } else {
                self.helpers(frame).await?
            };
            for arg in &args {
                if let Arg::Element(element) = arg
                    && element.handle.document != helpers.document
                {
                    return Err(anyhow::Error::new(StaleContext).context("The element's document changed (the frame navigated or re-rendered); resolve it again."));
                }
            }
            let (encoded_args, declaration) = encode_call(method, &args);
            let result = self
                .guard_dialog(self.driver.call(
                    &Receiver::Ref(helpers.clone()),
                    &declaration,
                    &encoded_args,
                    CallOptions {
                        returns: if by_value { Returns::Json } else { Returns::Ref },
                        await_promise: true,
                        user_activation: false,
                    },
                ))
                .await;
            match result {
                Err(error) if is_stale(&error) => {
                    self.forget_world(frame, helpers.document);
                    if has_handles || attempt >= 3 {
                        return Err(anyhow::Error::new(StaleContext).context("The page navigated or re-rendered while browse was reading it; try again."));
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
                Err(error) => return Err(error),
                Ok(Err(err)) => bail!("{}", err.message),
                Ok(Ok(evaluated)) => {
                    if let Evaluated::Node(ref h) | Evaluated::Object(ref h) = evaluated {
                        self.track_transient(h.clone());
                    }
                    return Ok(evaluated);
                }
            }
        }
    }

    pub async fn call_value(&self, frame: &str, method: &str, args: Vec<Arg>, injected: bool) -> Result<Value> {
        match self.call(frame, method, args, true, injected).await? {
            Evaluated::Json(value) => Ok(value),
            _ => Ok(Value::Null),
        }
    }

    /// Calls a helper method once without retrying across document generations. Returns `StaleContext` if the frame's
    /// generation no longer matches `expected_generation` or if the driver call goes stale.
    pub(crate) async fn call_value_for_generation(
        &self,
        frame: &str,
        expected_generation: Option<u64>,
        method: &str,
        args: Vec<Arg>,
    ) -> Result<Value> {
        if self.frame(frame).map(|f| f.generation) != expected_generation {
            return Err(anyhow::Error::new(StaleContext));
        }
        let helpers = self.helpers(frame).await?;
        if expected_generation.is_some_and(|expected| helpers.document.0 != expected)
            || self.frame(frame).map(|f| f.generation) != expected_generation
        {
            return Err(anyhow::Error::new(StaleContext));
        }
        let (encoded_args, declaration) = encode_call(method, &args);
        let result = self
            .guard_dialog(self.driver.call(
                &Receiver::Ref(helpers.clone()),
                &declaration,
                &encoded_args,
                CallOptions { returns: Returns::Json, await_promise: true, user_activation: false },
            ))
            .await;
        match result {
            Err(error) if is_stale(&error) => {
                self.forget_world(frame, helpers.document);
                Err(anyhow::Error::new(StaleContext))
            }
            Err(error) => Err(error),
            Ok(Err(err)) => bail!("{}", err.message),
            Ok(Ok(Evaluated::Json(value))) => Ok(value),
            Ok(Ok(_)) => Ok(Value::Null),
        }
    }

    pub async fn call_element(
        &self,
        element: &Element,
        method: &str,
        mut args: Vec<Arg>,
        injected: bool,
    ) -> Result<Value> {
        args.insert(0, Arg::Element(element.clone()));
        self.call_value(&element.frame, method, args, injected).await
    }

    pub async fn call_element_result(
        &self,
        frame: &str,
        method: &str,
        args: Vec<Arg>,
        injected: bool,
    ) -> Result<ElementOr> {
        match self.call(frame, method, args, false, injected).await? {
            Evaluated::Node(handle) => Ok(ElementOr::Element(Element {
                frame: frame.to_string(),
                handle,
            })),
            Evaluated::Json(Value::String(status)) => Ok(ElementOr::Status(status)),
            _ => Ok(ElementOr::Status("none".into())),
        }
    }

    pub async fn content_frame(&self, element: &Element, timeout: Duration) -> Result<String> {
        let Some(frame_id) = self
            .guard_dialog(self.driver.content_frame(&element.handle))
            .await?
        else {
            bail!("The element is not an iframe, or its frame is not attached yet.");
        };
        let id = frame_id.as_str().to_string();
        let found = self
            .wait_until(timeout, Duration::from_millis(50), |page| page.frame(&id).is_some())
            .await;
        if !found {
            return Err(anyhow::Error::new(FrameUnavailable("The iframe's document is not available (it may still be loading, or be cross-origin and not attached).")));
        }
        Ok(id)
    }

    pub async fn frame_owner(&self, frame: &str) -> Result<Element> {
        let handle = self
            .guard_dialog(self.driver.frame_element(&FrameId::from(frame)))
            .await?;
        self.track_transient(handle.clone());
        Ok(Element {
            frame: handle.frame.as_str().to_string(),
            handle,
        })
    }

    /// Walks iframe owners between `element.frame` and the main frame, shifting `local` into main-frame viewport CSS
    /// coordinates and returning each enclosing iframe element alongside its shifted coordinate.
    pub(crate) async fn offset_to_page(&self, element: &Element, point: crate::human::Point) -> Result<(crate::human::Point, Vec<(Element, crate::human::Point)>)> {
        let mapped = self.offset_to_page_with_origin(element, point).await?;
        Ok((mapped.point, mapped.chain))
    }

    /// Like [`Self::offset_to_page`], also returning `element.frame`'s `(0, 0)` origin in main-frame viewport CSS
    /// coordinates from the same ancestor walk.
    pub(crate) async fn offset_to_page_with_origin(&self, element: &Element, mut point: crate::human::Point) -> Result<PageOffset> {
        let main = self.main_frame();
        let mut origin = crate::human::Point { x: 0.0, y: 0.0 };
        let mut chain = Vec::new();
        let mut frame = element.frame.clone();
        while frame != main {
            let owner = self.frame_owner(&frame).await?;
            let offset = self.call_element(&owner, "frameOffset", vec![], false).await?;
            // A transformed iframe (a checkout overlay scaling in) draws its content scaled.
            let scale_x = offset["scaleX"].as_f64().filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0);
            let scale_y = offset["scaleY"].as_f64().filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0);
            let ox = offset["x"].as_f64().unwrap_or(0.0);
            let oy = offset["y"].as_f64().unwrap_or(0.0);
            point.x = ox + point.x * scale_x;
            point.y = oy + point.y * scale_y;
            origin.x = ox + origin.x * scale_x;
            origin.y = oy + origin.y * scale_y;
            frame = owner.frame.clone();
            chain.push((owner, point));
            if chain.len() > 16 {
                bail!("iframes nested too deeply");
            }
        }
        Ok(PageOffset { point, origin, chain })
    }

    /// Scrolls `element` into view using browse's isolated-world helper.
    pub async fn scroll_element_into_view(&self, element: &Element) -> Result<()> {
        self.call_element(element, "scrollIntoView", vec![], false).await?;
        Ok(())
    }

    /// The element's bounding box in main-frame viewport CSS pixels, walking through any enclosing iframes.
    pub async fn element_rect_in_page(&self, element: &Element) -> Result<(f64, f64, f64, f64)> {
        if element.frame != self.main_frame() {
            // Inside an iframe only what its own viewport shows is painted.
            let _ = self.scroll_element_into_view(element).await;
        }
        let (x, y, width, height) = self.element_box(element).await?;
        if width <= 0.0 || height <= 0.0 {
            browse_core::bail_user!("the element has no visible size");
        }
        Ok((x, y, width, height))
    }

    /// The element's bounding box in main-frame viewport CSS pixels as it is now (nothing scrolls), walking through any
    /// enclosing iframes; a zero size is returned as is.
    pub async fn element_box(&self, element: &Element) -> Result<(f64, f64, f64, f64)> {
        let rect = self.call_element(element, "rect", vec![], false).await?;
        let (Some(x), Some(y), Some(width), Some(height)) =
            (rect["x"].as_f64(), rect["y"].as_f64(), rect["width"].as_f64(), rect["height"].as_f64())
        else {
            browse_core::bail_user!("the element has no box");
        };
        if element.frame == self.main_frame() {
            return Ok((x, y, width, height));
        }
        let (origin, _) = self.offset_to_page(element, crate::human::Point { x, y }).await?;
        let (corner, _) = self.offset_to_page(element, crate::human::Point { x: x + width, y: y + height }).await?;
        Ok((origin.x, origin.y, corner.x - origin.x, corner.y - origin.y))
    }

    pub async fn adopt_main_world(&self, element: &Element) -> Result<RemoteRef> {
        let handle = self
            .guard_dialog(self.driver.adopt(&element.handle, World::Main))
            .await?;
        self.track_transient(handle.clone());
        Ok(handle)
    }

    pub async fn release_object(&self, element: &Element) {
        self.shared.driver.release(vec![element.handle.clone()]).await;
    }

    pub async fn release(&self) {
        if self.dialog().is_some() || self.pending_navigation().is_some() {
            return;
        }
        let mut handles = std::mem::take(&mut *self.transient.handles.lock().unwrap());
        handles.extend(std::mem::take(&mut self.shared.state.lock().unwrap().transient));
        if !handles.is_empty() {
            self.shared.driver.release(handles).await;
        }
    }

    pub async fn probe_responsive(&self, frame_id: &str) -> bool {
        let realm = Realm { frame: FrameId::from(frame_id), world: World::Isolated };
        self.shared
            .driver
            .evaluate(&realm, "0", CallOptions { returns: Returns::Json, await_promise: false, user_activation: false })
            .await
            .is_ok()
    }

    pub async fn interrupt(&self, frame_id: Option<&str>) -> bool {
        let frame = frame_id.map(FrameId::from);
        self.driver.interrupt(frame.as_ref()).await.is_ok()
    }

    pub fn media_emulation(&self) -> MediaEmulation {
        self.shared.state.lock().unwrap().media.clone()
    }

    pub fn set_media_emulation(&self, media: MediaEmulation) {
        self.shared.state.lock().unwrap().media = media;
    }

    pub fn platform(&self) -> Option<String> {
        self.shared.state.lock().unwrap().platform.clone()
    }

    pub fn set_platform(&self, platform: String) {
        self.shared.state.lock().unwrap().platform = Some(platform);
    }
}

#[derive(Debug, Clone)]
pub enum Arg {
    Value(Value),
    Element(Element),
    Undefined,
}

/// Encodes arguments for `helpers[method](...args)` as a JSON string + remote handles so nulls survive every protocol.
pub fn encode_call(method: &str, args: &[Arg]) -> (Vec<DriverArg>, String) {
    let mut handles = Vec::new();
    let spec: Vec<Value> = args
        .iter()
        .map(|arg| match arg {
            Arg::Value(value) => json!({ "v": value }),
            Arg::Element(element) => {
                handles.push(DriverArg::Ref(element.handle.clone()));
                json!({ "h": handles.len() - 1 })
            }
            Arg::Undefined => json!({ "u": 1 }),
        })
        .collect();
    let mut arguments = vec![DriverArg::Json(Value::String(Value::Array(spec).to_string()))];
    arguments.extend(handles);
    let declaration = format!(
        "function (spec, ...handles) {{ const args = JSON.parse(spec).map((a) => \"h\" in a ? handles[a.h] : \"u\" in a ? undefined : a.v); return this.{method}(...args) }}"
    );
    (arguments, declaration)
}

pub fn v(value: impl serde::Serialize) -> Arg {
    Arg::Value(serde_json::to_value(value).unwrap_or(Value::Null))
}

#[derive(Debug, Clone)]
pub enum ElementOr {
    Element(Element),
    Status(String),
}

pub fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let cut: String = value.chars().take(max).collect();
    format!("{cut}…")
}

impl Shared {
    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    fn push(&self, state: &mut TabState, event: TabEvent) {
        state.seq += 1;
        let seq = state.seq;
        state.events.push((seq, event));
        if state.events.len() > MAX_EVENTS {
            let drop = state.events.len() - MAX_EVENTS;
            state.events.drain(..drop);
        }
    }

    fn sync_frames(&self, frames: &[Frame]) {
        let mut state = self.state.lock().unwrap();
        let present: HashSet<String> = frames.iter().map(|f| f.id.as_str().to_string()).collect();
        if let Some(first) = frames.first() {
            state.main_frame = first.id.as_str().to_string();
        }
        state.frames.retain(|id, _| present.contains(id));
        state.worlds.retain(|id, _| present.contains(id));
        for frame in frames {
            let id = frame.id.as_str().to_string();
            let entry = state.frames.entry(id.clone()).or_insert_with(|| FrameInfo {
                id,
                parent: frame.parent.as_ref().map(|p| p.as_str().to_string()),
                url: frame.url.clone(),
                name: frame.name.clone(),
                navigation: None,
                lifecycle: HashSet::new(),
                generation: frame.document.0,
                committed_at: None,
            });
            entry.parent = frame.parent.as_ref().map(|p| p.as_str().to_string());
            entry.url = frame.url.clone();
            entry.name = frame.name.clone();
            if entry.generation != frame.document.0 {
                entry.generation = frame.document.0;
                entry.lifecycle.clear();
            }
        }
        drop(state);
        self.bump();
    }

    /// browse answered dialog `seq`: it closes if it is still the open one.
    fn answered(&self, seq: u64, accepted: bool, auto: bool) {
        let current = self.state.lock().unwrap().dialog_seq == seq;
        if current {
            self.clear_dialog(Some(accepted), auto);
        }
    }

    /// The browser has no dialog open while browse still records dialog `seq`: its close was never reported.
    fn vanished(&self, seq: u64) {
        let current = {
            let mut state = self.state.lock().unwrap();
            let current = state.dialog_seq == seq;
            if current {
                state.close_events = seq;
            }
            current
        };
        if current {
            self.clear_dialog(None, false);
        }
    }

    fn clear_dialog(&self, accepted: Option<bool>, auto: bool) {
        let mut state = self.state.lock().unwrap();
        let auto = auto || std::mem::take(&mut state.answering_auto);
        if state.dialog.take().is_some()
            && let Some(accepted) = accepted
        {
            self.push(&mut state, TabEvent::DialogClosed { accepted, auto });
        }
        self.dialog_open.send_replace(false);
        drop(state);
        self.bump();
    }

    fn remove_frame_tree(state: &mut TabState, id: &str) {
        let children: Vec<String> = state
            .frames
            .values()
            .filter(|f| f.parent.as_deref() == Some(id))
            .map(|f| f.id.clone())
            .collect();
        for child in children {
            Self::remove_frame_tree(state, &child);
        }
        state.frames.remove(id);
        state.worlds.remove(id);
    }

    fn handle(self: &Arc<Self>, event: PageEvent) {
        match event {
            PageEvent::FrameAttached(frame) => {
                let mut state = self.state.lock().unwrap();
                let id = frame.id.as_str().to_string();
                let parent = frame.parent.as_ref().map(|p| p.as_str().to_string());
                let entry = state.frames.entry(id.clone()).or_insert_with(|| FrameInfo {
                    id,
                    parent: parent.clone(),
                    url: frame.url.clone(),
                    name: frame.name.clone(),
                    navigation: None,
                    lifecycle: HashSet::new(),
                    generation: frame.document.0,
                    committed_at: None,
                });
                if parent.is_some() {
                    entry.parent = parent;
                }
                if !frame.url.is_empty() {
                    entry.url = frame.url;
                }
                if !frame.name.is_empty() {
                    entry.name = frame.name;
                }
                if entry.generation != frame.document.0 {
                    entry.generation = frame.document.0;
                    entry.lifecycle.clear();
                }
            }
            PageEvent::FrameDetached(frame_id) => {
                let mut state = self.state.lock().unwrap();
                Self::remove_frame_tree(&mut state, frame_id.as_str());
            }
            PageEvent::Committed { frame, document, navigation, url, name } => {
                let id = frame.as_str().to_string();
                let mut state = self.state.lock().unwrap();
                // A prerender activation or main-frame swap detaches the old main frame before committing a new
                // top-level frame under a different ID; a child frame with a parent must not claim main_frame.
                let main_gone = !state.main_frame.is_empty() && !state.frames.contains_key(&state.main_frame);
                let is_top_level = state.frames.get(&id).is_none_or(|f| f.parent.is_none());
                let is_main = state.main_frame == id || state.main_frame.is_empty() || (main_gone && is_top_level);
                if is_main {
                    state.main_frame = id.clone();
                }
                let entry = state.frames.entry(id.clone()).or_insert_with(|| FrameInfo {
                    id: id.clone(),
                    parent: None,
                    url: String::new(),
                    name: String::new(),
                    navigation: None,
                    lifecycle: HashSet::new(),
                    generation: document.0,
                    committed_at: None,
                });
                entry.url = url.clone();
                entry.name = name;
                let replaced = std::mem::replace(&mut entry.navigation, navigation.clone());
                if entry.generation != document.0 {
                    entry.generation = document.0;
                    entry.lifecycle.clear();
                    entry.committed_at = Some(std::time::Instant::now());
                }
                state.worlds.remove(&id);
                if is_main {
                    if let (Some(old), Some(new)) = (replaced, navigation)
                        && old != new
                    {
                        state.replaced.push((old, new));
                        if state.replaced.len() > MAX_REPLACED {
                            state.replaced.remove(0);
                        }
                    }
                    state.pending_navigation = None;
                    self.push(&mut state, TabEvent::Navigated { url, same_document: false });
                }
            }
            PageEvent::UrlChanged { frame, url } => {
                let id = frame.as_str().to_string();
                let mut state = self.state.lock().unwrap();
                let is_main = state.main_frame == id;
                if let Some(entry) = state.frames.get_mut(&id) {
                    entry.url = url.clone();
                }
                if is_main {
                    self.push(&mut state, TabEvent::Navigated { url, same_document: true });
                }
            }
            PageEvent::NavigationStarted { frame, url, .. } => {
                let mut state = self.state.lock().unwrap();
                if state.main_frame == frame.as_str() {
                    state.pending_navigation = Some(url.clone());
                    self.push(&mut state, TabEvent::NavigationStarted { url });
                }
            }
            PageEvent::NavigationAborted { frame } => {
                let mut state = self.state.lock().unwrap();
                if state.main_frame == frame.as_str() {
                    state.pending_navigation = None;
                }
            }
            PageEvent::Loaded { frame, document, state: load_state } => {
                let mut state = self.state.lock().unwrap();
                if let Some(entry) = state.frames.get_mut(frame.as_str()) {
                    if entry.generation != document.0 {
                        entry.generation = document.0;
                        entry.lifecycle.clear();
                    }
                    entry.lifecycle.insert(load_state);
                }
            }
            PageEvent::DialogOpened(dialog) => {
                let mut state = self.state.lock().unwrap();
                state.dialog = Some(dialog.clone());
                state.dialog_seq += 1;
                let seq = state.dialog_seq;
                let policy = state.dialog_policy;
                let prompt_text = state
                    .auto_prompt_text
                    .clone()
                    .unwrap_or_else(|| dialog.default_prompt.clone());
                self.push(&mut state, TabEvent::Dialog(dialog.clone()));
                self.dialog_open.send_replace(true);
                drop(state);
                let auto = match policy {
                    _ if dialog.kind == DialogKind::BeforeUnload => Some(true),
                    Some(DialogPolicy::Accept) => Some(true),
                    Some(DialogPolicy::Dismiss) => Some(false),
                    _ => None,
                };
                self.state.lock().unwrap().answering_auto = auto.is_some();
                if let Some(accept) = auto {
                    let shared = self.clone();
                    tokio::spawn(browse_core::run_internal(async move {
                        let prompt = (accept && dialog.kind == DialogKind::Prompt).then_some(prompt_text.as_str());
                        match shared.driver.answer_dialog(accept, prompt).await {
                            Ok(()) => shared.answered(seq, accept, true),
                            Err(DriverError::NoDialog) => shared.vanished(seq),
                            Err(_) => {}
                        }
                    }));
                }
            }
            PageEvent::DialogClosed { accepted } => {
                // A close names no dialog: closes come in order, one per dialog. Chrome can report a dialog's close
                // after the page already opened the next one, which must stay open.
                let current = {
                    let mut state = self.state.lock().unwrap();
                    // Never more closes than opens: a close for a dialog already counted closed changes nothing.
                    state.close_events = (state.close_events + 1).min(state.dialog_seq);
                    state.close_events == state.dialog_seq
                };
                if current {
                    self.clear_dialog(Some(accepted), false);
                }
                return;
            }
            PageEvent::PopupOpened { url } => {
                let mut state = self.state.lock().unwrap();
                self.push(&mut state, TabEvent::Popup { url });
            }
            PageEvent::Closed(reason) => {
                let mut state = self.state.lock().unwrap();
                state.closed = true;
                if matches!(reason, browse_core::CloseReason::Crashed) {
                    self.push(&mut state, TabEvent::Crashed);
                }
            }
        }
        self.bump();
    }
}

async fn pump(shared: Arc<Shared>, mut events: broadcast::Receiver<PageEvent>) {
    loop {
        match events.recv().await {
            Ok(event) => shared.handle(event),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if let Ok(frames) = shared.driver.frames().await {
                    shared.sync_frames(&frames);
                }
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
    shared.state.lock().unwrap().closed = true;
    shared.bump();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_arguments_keep_nulls() {
        let (arguments, declaration) = encode_call(
            "refResolve",
            &[Arg::Value(Value::Null), v(json!({ "a": null })), Arg::Undefined],
        );
        assert_eq!(arguments.len(), 1);
        let DriverArg::Json(Value::String(raw)) = &arguments[0] else {
            panic!("expected encoded JSON string");
        };
        let spec: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(spec, json!([{ "v": null }, { "v": { "a": null } }, { "u": 1 }]));
        assert!(declaration.contains("this.refResolve(...args)"));
    }

    /// A tab whose browser reports a dialog closed before it answers the command that closed it, as Firefox does.
    struct EarlyCloseTab {
        events: broadcast::Sender<PageEvent>,
        /// A dialog the page opens as soon as the current one is answered.
        next: Mutex<Option<Dialog>>,
        late: bool,
        /// The browser shows no dialog: its close was never reported.
        gone: bool,
        /// The driver can't see native dialogs, as the Firefox WebExtension can't.
        blind: bool,
        /// The browser takes a while to answer, and reports the close only then.
        slow: bool,
    }

    #[async_trait::async_trait]
    impl browse_core::CaptureDriver for EarlyCloseTab {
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
    impl TabDriver for EarlyCloseTab {
        fn events(&self) -> broadcast::Receiver<PageEvent> {
            self.events.subscribe()
        }
        async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> {
            Ok(vec![browse_core::Frame { id: FrameId::from("top"), parent: None, url: "about:blank".into(), name: String::new(), document: browse_core::DocumentId(1) }])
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
        async fn evaluate(&self, _: &Realm, _: &str, _: CallOptions) -> browse_core::Eval {
            Err(DriverError::Unsupported("evaluate"))
        }
        async fn call(&self, _: &Receiver, _: &str, _: &[DriverArg], _: CallOptions) -> browse_core::Eval {
            Err(DriverError::Unsupported("call"))
        }
        async fn call_with_timeout(&self, _: &Receiver, _: &str, _: &[DriverArg], _: CallOptions, timeout: Option<Duration>) -> browse_core::Eval {
            Ok(Ok(Evaluated::Json(json!(timeout.map(|d| d.as_millis() as u64)))))
        }
        async fn release(&self, _: Vec<RemoteRef>) {}
        async fn adopt(&self, _: &RemoteRef, _: World) -> browse_core::DriverResult<RemoteRef> {
            Err(DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, _: &FrameId) -> browse_core::DriverResult<RemoteRef> {
            Err(DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _: &RemoteRef) -> browse_core::DriverResult<Option<FrameId>> {
            Ok(None)
        }
        async fn set_files(&self, _: &RemoteRef, _: &[std::path::PathBuf]) -> browse_core::DriverResult<()> {
            Err(DriverError::Unsupported("set_files"))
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
        async fn drag(&self, _: (f64, f64), _: (f64, f64), _: &[browse_core::PointerStep], _: browse_core::Modifiers) -> browse_core::DragDelivery {
            browse_core::DragDelivery::Acked(browse_core::DragOutcome::NotDraggable)
        }
        async fn answer_dialog(&self, accept: bool, _: Option<&str>) -> browse_core::DriverResult<()> {
            if self.gone {
                return Err(DriverError::NoDialog);
            }
            if self.slow {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if self.late {
                // As Chrome can: answered at once, then the next dialog opens before the first one's close arrives.
                let events = self.events.clone();
                let next = self.next.lock().unwrap().take();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if let Some(next) = next {
                        let _ = events.send(PageEvent::DialogOpened(next));
                    }
                    let _ = events.send(PageEvent::DialogClosed { accepted: accept });
                });
                return Ok(());
            }
            let _ = self.events.send(PageEvent::DialogClosed { accepted: accept });
            if let Some(next) = self.next.lock().unwrap().take() {
                let _ = self.events.send(PageEvent::DialogOpened(next));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(())
        }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> {
            Err(DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> {
            Err(DriverError::Unsupported("screenshot"))
        }
        fn reports_dialogs(&self) -> bool {
            !self.blind
        }
        fn capture(&self) -> &dyn browse_core::CaptureDriver {
            self
        }
    }

    #[tokio::test]
    async fn an_auto_answered_dialog_is_reported_as_auto_even_when_its_close_comes_first() {
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind: false, slow: false });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        page.set_dialog_policy(Some(DialogPolicy::Accept), None);
        let dialog = Dialog { kind: DialogKind::Confirm, message: "Proceed?".into(), default_prompt: String::new(), url: "about:blank".into() };
        tab.events.send(PageEvent::DialogOpened(dialog)).unwrap();
        let started = std::time::Instant::now();
        while page.events_since(0).iter().all(|e| !matches!(e, TabEvent::DialogClosed { .. })) {
            assert!(started.elapsed() < Duration::from_secs(5), "the dialog never closed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let closes: Vec<(bool, bool)> = page
            .events_since(0)
            .iter()
            .filter_map(|e| match e {
                TabEvent::DialogClosed { accepted, auto } => Some((*accepted, *auto)),
                _ => None,
            })
            .collect();
        assert_eq!(closes, vec![(true, true)]);
    }

    #[tokio::test]
    async fn beforeunload_is_always_accepted_even_when_auto_is_dismiss() {
        let cases = [
            (None, DialogKind::BeforeUnload, true),
            (Some(DialogPolicy::Accept), DialogKind::BeforeUnload, true),
            (Some(DialogPolicy::Dismiss), DialogKind::BeforeUnload, true),
            (Some(DialogPolicy::Dismiss), DialogKind::Alert, false),
            (Some(DialogPolicy::Dismiss), DialogKind::Confirm, false),
            (Some(DialogPolicy::Dismiss), DialogKind::Prompt, false),
        ];
        for (policy, kind, expected) in cases {
            let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind: false, slow: false });
            let page = TabPage::attach(1, tab.clone()).await.unwrap();
            page.set_dialog_policy(policy, None);
            let dialog = Dialog { kind, message: "Leave?".into(), default_prompt: String::new(), url: "about:blank".into() };
            tab.events.send(PageEvent::DialogOpened(dialog)).unwrap();
            assert!(
                page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| {
                    p.events_since(0).iter().any(|e| matches!(e, TabEvent::DialogClosed { .. }))
                })
                .await,
                "the dialog never closed for {policy:?} / {kind:?}"
            );
            let closes: Vec<(bool, bool)> = page
                .events_since(0)
                .iter()
                .filter_map(|e| match e {
                    TabEvent::DialogClosed { accepted, auto } => Some((*accepted, *auto)),
                    _ => None,
                })
                .collect();
            assert_eq!(closes, vec![(expected, true)], "unexpected answer for {policy:?} / {kind:?}");
            assert!(page.dialog().is_none());
        }
    }

    /// Issue #809: a page that redirects by script while it is still loading replaces the navigation being waited
    /// for; the wait follows the redirect instead of running out its timeout. A navigation that never committed
    /// isn't taken for the document it would replace.
    #[tokio::test]
    async fn a_lifecycle_wait_follows_a_script_redirect_that_replaced_its_navigation() {
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind: false, slow: false });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        let commit = |document: u64, navigation: &str, url: &str| {
            let frame = FrameId::from("top");
            let navigation = Some(NavigationId::from(navigation.to_string()));
            tab.events.send(PageEvent::Committed { frame, document: DocumentId(document), navigation, url: url.into(), name: String::new() }).unwrap();
        };
        let load = |document: u64| {
            tab.events.send(PageEvent::Loaded { frame: FrameId::from("top"), document: DocumentId(document), state: LoadState::Load }).unwrap();
        };
        commit(2, "old", "https://a.example/done");
        load(2);
        let deadline = || std::time::Instant::now() + Duration::from_millis(600);
        let redirect = NavigationId::from("redirect".to_string());
        assert!(!crate::navigation::wait_lifecycle(&page, LoadState::Load, Some(&redirect), deadline()).await);

        commit(3, "redirect", "https://a.example/redirect");
        commit(4, "done", "https://a.example/done");
        load(4);
        let started = std::time::Instant::now();
        assert!(crate::navigation::wait_lifecycle(&page, LoadState::Load, Some(&redirect), deadline()).await);
        assert!(started.elapsed() < Duration::from_millis(500), "took {:?}", started.elapsed());
        assert_eq!(page.latest_navigation(&redirect), NavigationId::from("done".to_string()));
        assert_eq!(page.latest_navigation(&NavigationId::from("elsewhere".to_string())), NavigationId::from("elsewhere".to_string()));
    }

    #[tokio::test]
    async fn a_call_that_opens_an_auto_answered_dialog_returns_its_result() {
        for policy in [Some(DialogPolicy::Accept), Some(DialogPolicy::Dismiss), None] {
            let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind: false, slow: true });
            let page = TabPage::attach(1, tab.clone()).await.unwrap();
            page.set_dialog_policy(policy, None);
            // As a script calling confirm() does: the call goes on once the dialog is answered.
            let call = async {
                tab.events.send(PageEvent::DialogOpened(dialog("Sure?"))).unwrap();
                while page.events_since(0).iter().all(|e| !matches!(e, TabEvent::Dialog(_))) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                while page.dialog().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(42)
            };
            let result = tokio::time::timeout(Duration::from_secs(5), page.guard_dialog(call)).await.expect("the call never ended");
            match policy {
                Some(_) => assert_eq!(result.unwrap(), 42),
                None => assert!(result.unwrap_err().to_string().contains("dialog is open"), "a dialog the caller must answer still stops the call"),
            }
            if policy.is_some() {
                page.ensure_no_dialog().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn answering_a_dialog_keeps_the_one_the_page_opened_next() {
        for late in [false, true] {
            answer_then_next(late).await;
        }
    }

    async fn answer_then_next(late: bool) {
        let confirm = Dialog { kind: DialogKind::Confirm, message: "second".into(), default_prompt: String::new(), url: "about:blank".into() };
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(Some(confirm)), late, gone: false, blind: false, slow: false });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        let alert = Dialog { kind: DialogKind::Alert, message: "first".into(), default_prompt: String::new(), url: "about:blank".into() };
        tab.events.send(PageEvent::DialogOpened(alert)).unwrap();
        assert!(page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| p.dialog().is_some()).await);
        let answered = page.handle_dialog(true, None).await.unwrap();
        assert_eq!(answered.message, "first");
        assert!(page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| p.dialog().is_some_and(|d| d.message == "second")).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(page.dialog().map(|d| d.message), Some("second".to_string()), "the second dialog is still open (late: {late})");
    }

    fn dialog(message: &str) -> Dialog {
        Dialog { kind: DialogKind::Alert, message: message.into(), default_prompt: String::new(), url: "about:blank".into() }
    }

    /// The next dialog opens and closes, and the tab sees it close: the count of closes is back in step.
    async fn next_dialog_closes(tab: &EarlyCloseTab, page: &Arc<TabPage>) {
        tab.events.send(PageEvent::DialogOpened(dialog("next"))).unwrap();
        assert!(page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| p.dialog().is_some_and(|d| d.message == "next")).await);
        tab.events.send(PageEvent::DialogClosed { accepted: true }).unwrap();
        assert!(page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| p.dialog().is_none()).await, "the next dialog's close clears it");
    }

    #[tokio::test]
    async fn a_dialog_the_browser_no_longer_shows_is_forgotten_when_answering_it() {
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: true, blind: false, slow: false });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        tab.events.send(PageEvent::DialogOpened(dialog("lost"))).unwrap();
        assert!(page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| p.dialog().is_some()).await);
        let error = page.handle_dialog(true, None).await.unwrap_err().to_string();
        assert!(error.contains("No dialog was left to answer"), "{error}");
        assert!(page.dialog().is_none());
        page.ensure_no_dialog().await.unwrap();
        next_dialog_closes(&tab, &page).await;
    }

    #[tokio::test]
    async fn a_dialog_the_browser_no_longer_shows_is_forgotten_by_the_auto_policy() {
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: true, blind: false, slow: false });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        page.set_dialog_policy(Some(DialogPolicy::Accept), None);
        tab.events.send(PageEvent::DialogOpened(dialog("lost"))).unwrap();
        let opened = |p: &TabPage| p.events_since(0).iter().any(|e| matches!(e, TabEvent::Dialog(_)));
        assert!(page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| opened(p) && p.dialog().is_none()).await);
        page.set_dialog_policy(None, None);
        next_dialog_closes(&tab, &page).await;
    }

    #[tokio::test]
    async fn a_dialog_whose_frame_was_removed_counts_as_closed() {
        // The driver reports a close for a dialog whose iframe went away, then the page opens and closes another.
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind: false, slow: false });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        tab.events.send(PageEvent::DialogOpened(dialog("framed"))).unwrap();
        assert!(page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| p.dialog().is_some()).await);
        tab.events.send(PageEvent::DialogClosed { accepted: false }).unwrap();
        assert!(page.wait_until(Duration::from_secs(5), Duration::from_millis(10), |p| p.dialog().is_none()).await);
        next_dialog_closes(&tab, &page).await;
    }

    #[tokio::test]
    async fn answering_on_a_driver_that_cannot_see_dialogs_says_so() {
        for (blind, expected) in [(false, "No dialog is open on this tab."), (true, "can't see or answer native alert, confirm or prompt dialogs")] {
            let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind, slow: false });
            let page = TabPage::attach(1, tab).await.unwrap();
            let error = page.handle_dialog(true, None).await.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn a_close_with_no_dialog_left_to_close_is_ignored() {
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind: false, slow: false });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        tab.events.send(PageEvent::DialogClosed { accepted: true }).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        next_dialog_closes(&tab, &page).await;
    }

    #[tokio::test]
    async fn a_swapped_main_frame_becomes_main_and_clears_pending_navigation() {
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind: false, slow: false });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        let seq = page.event_seq();
        let target = "https://example.com/target";
        tab.events.send(PageEvent::NavigationStarted { frame: FrameId::from("top"), navigation: None, url: target.into() }).unwrap();
        tab.events.send(PageEvent::FrameDetached(FrameId::from("top"))).unwrap();
        // A child frame committing while the old main frame is gone must not become main_frame.
        tab.events.send(PageEvent::FrameAttached(Frame {
            id: FrameId::from("child"),
            parent: Some(FrameId::from("next")),
            url: "https://example.com/child".into(),
            name: String::new(),
            document: DocumentId(2),
        })).unwrap();
        tab.events.send(PageEvent::Committed {
            frame: FrameId::from("child"),
            document: DocumentId(2),
            navigation: None,
            url: "https://example.com/child".into(),
            name: String::new(),
        }).unwrap();
        tab.events.send(PageEvent::FrameAttached(Frame {
            id: FrameId::from("next"),
            parent: None,
            url: target.into(),
            name: String::new(),
            document: DocumentId(3),
        })).unwrap();
        tab.events.send(PageEvent::Committed {
            frame: FrameId::from("next"),
            document: DocumentId(3),
            navigation: None,
            url: target.into(),
            name: String::new(),
        }).unwrap();
        assert!(page.wait_until(Duration::from_secs(2), Duration::from_millis(10), |p| p.main_frame() == "next").await);
        assert_eq!(page.main_url(), target);
        assert_eq!(page.pending_navigation(), None);
        assert!(page.events_since(seq).iter().any(|e| matches!(e, TabEvent::Navigated { url, same_document: false } if url == target)));
    }

    #[tokio::test(start_paused = true)]
    async fn call_driver_with_timeout_recomputes_budget_after_auto_dialog() {
        let tab = Arc::new(EarlyCloseTab { events: broadcast::channel(16).0, next: Mutex::new(None), late: false, gone: false, blind: false, slow: true });
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        page.set_dialog_policy(Some(DialogPolicy::Accept), None);
        let receiver = Receiver::Global(Realm { frame: FrameId::from("top"), world: World::Isolated });
        let opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };

        // Auto-dialog closure takes 50 ms: a 20 ms budget expires before calling the driver.
        tab.events.send(PageEvent::DialogOpened(dialog("slow-1"))).unwrap();
        assert!(page.wait_until(Duration::from_secs(1), Duration::from_millis(5), |p| p.dialog().is_some()).await);
        let err = page.call_driver_with_timeout(&receiver, "() => 1", &[], opts, Some(Duration::from_millis(20))).await.unwrap_err();
        assert!(matches!(err.downcast_ref::<DriverError>(), Some(DriverError::Timeout(d)) if *d == Duration::from_millis(20)), "{err:?}");

        // A 200 ms budget is shrunk by the 50 ms spent waiting for the auto-dialog to close.
        tab.events.send(PageEvent::DialogOpened(dialog("slow-2"))).unwrap();
        assert!(page.wait_until(Duration::from_secs(1), Duration::from_millis(5), |p| p.dialog().is_some()).await);
        let res = page.call_driver_with_timeout(&receiver, "() => 1", &[], opts, Some(Duration::from_millis(200))).await.unwrap().unwrap();
        let Evaluated::Json(value) = res else { panic!("expected json, got {res:?}") };
        let remaining_ms = value.as_u64().expect("expected remaining timeout ms");
        assert!((1..=150).contains(&remaining_ms), "expected remaining budget, got {remaining_ms} ms");
    }

    #[test]
    fn fragment_changes() {
        assert!(browse_core::is_fragment_change("https://a.example/x", "https://a.example/x#top"));
        assert!(browse_core::is_fragment_change("https://a.example/x#a", "https://a.example/x#b"));
        assert!(!browse_core::is_fragment_change("https://a.example/x", "https://a.example/y#top"));
        assert!(!browse_core::is_fragment_change("https://a.example/x#a", "https://a.example/x"));
    }
}
