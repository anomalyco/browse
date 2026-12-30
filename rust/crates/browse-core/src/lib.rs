//! Shared contracts between the browse crates. Nothing here talks to a browser or mentions any specific browser
//! protocol: protocol crates (`browse-cdp`, `browse-bidi`, ...) implement `BrowserDriver`, `TabDriver`, and
//! `CaptureDriver`; the relay implements `Browser`; the page, capture, and script crates implement `Tool`s on top
//! of them; and the binary wires everything together.

pub mod driver;
pub mod features_gen;
pub mod files;
pub mod image;
pub mod protocol_gen;
pub mod rand;
pub mod sys;
#[cfg(feature = "testing")]
pub mod testing;
pub mod time;
pub mod wire_error;
#[cfg(feature = "ws")]
pub mod ws;

pub use wire_error::{Delivery, SideEffect, WireError};

pub use driver::{
    Arg, BodyKind, BrowserDriver, BrowserEvent, CallOptions, CaptureDriver, CloseReason, ConsoleEntry, ConsoleEvent,
    Dialog, DialogKind, DocumentId, DragDelivery, DragOutcome, DriverError, DriverInfo, DriverResult, Emulation, Eval, Evaluated,
    FileChooser, FileChooserArm, Frame, FrameId, Geolocation, GuardedTabDriver, Image, ImageFormat, JsError, KeyEvent,
    LoadState, MediaFeature, MediaOverride, Modifiers, MouseButton, NavigationError, NavigationErrorKind, NavigationId,
    NetQuiet, NetQuietDisarm, NetworkEvent, NetworkOptions, NetworkRequest, PageEvent, PdfOptions, PointerEvent, PointerStep, Realm, Receiver, Rect, RemoteRef,
    RequestId,
    ResponseHead, Returns, Screencast, ScreencastFrame, ScreencastOptions, Screenshot, ScreenshotArea, Subscription,
    TabDriver, TabPolicy, TargetId, Viewport, ViewportOverride, WindowPlacement, World, is_fragment_change, order_frames,
    scoped_driver,
};

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// A tool's failure the agent can act on, returned as a tool error result instead of a transport error.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct UserError(pub String);

#[macro_export]
macro_rules! bail_user {
    ($($arg:tt)*) => {
        return Err(::anyhow::Error::new($crate::UserError(format!($($arg)*))))
    };
}

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

pub type TabId = i64;

/// Why a string is not a valid [`SessionId`] or [`ScopeId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} id must be 1 to 128 ASCII letters, digits or any of '_', '.', ':', '-'")]
pub struct InvalidId(&'static str);

fn id_str(kind: &'static str, raw: &str) -> Result<Arc<str>, InvalidId> {
    let valid = (1..=128).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'));
    if valid { Ok(raw.into()) } else { Err(InvalidId(kind)) }
}

/// Validated string ids: 1 to 128 ASCII bytes in `[A-Za-z0-9_.:-]`, checked when parsed or deserialized.
macro_rules! validated_id {
    ($(#[$meta:meta])* $name:ident, $kind:literal) => {
        $(#[$meta])*
        #[derive(Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(Arc<str>);

        impl $name {
            pub fn parse(raw: &str) -> Result<Self, InvalidId> {
                id_str($kind, raw).map(Self)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::str::FromStr for $name {
            type Err = InvalidId;
            fn from_str(raw: &str) -> Result<Self, InvalidId> {
                Self::parse(raw)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = InvalidId;
            fn try_from(raw: &str) -> Result<Self, InvalidId> {
                Self::parse(raw)
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidId;
            fn try_from(raw: String) -> Result<Self, InvalidId> {
                Self::parse(&raw)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }
    };
}

validated_id!(
    /// The id of the agent session a call comes from (see [`SESSION_HEADER`]).
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    SessionId, "session"
);

validated_id!(
    /// The scope a host browser groups sessions under: sessions in one scope share its tabs.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    ScopeId, "scope"
);

/// How many times one [`EvictionBudget`] may evict foreign extension UI without substantive input reaching the page
/// in between. A popup that reopens each time the page regains focus would otherwise loop.
pub const PROTECTED_UI_EVICTION_LIMIT: u32 = 3;

/// Explicit capability authorizing eviction of another extension's UI in one `tab` (used only for explicit `Escape`
/// dismissal and autofill menus that open mid-`fill`/`type`). Clones share the counter and dismissal flag; concurrent
/// operations without this handle cannot inherit it.
#[derive(Debug, Clone)]
pub struct EvictionBudget {
    tab: TabId,
    evictions: Arc<std::sync::atomic::AtomicU32>,
    evicted: Arc<std::sync::atomic::AtomicBool>,
}

impl EvictionBudget {
    pub fn new(tab: TabId) -> Self {
        Self {
            tab,
            evictions: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            evicted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn allows(&self, tab: TabId) -> bool {
        self.tab == tab
    }

    /// Consumes one eviction slot for `tab`. Returns `false` for another tab or once
    /// [`PROTECTED_UI_EVICTION_LIMIT`] evictions ran without substantive input reaching the page.
    pub fn take(&self, tab: TabId) -> bool {
        use std::sync::atomic::Ordering;
        if self.tab != tab {
            return false;
        }
        self.evictions
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                (current < PROTECTED_UI_EVICTION_LIMIT).then_some(current + 1)
            })
            .is_ok()
    }

    /// Substantive input reached `tab`: restart the eviction count so a later popup isn't treated as a loop.
    pub fn reset_on_input(&self, tab: TabId) {
        if self.tab == tab {
            self.evictions.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Records that an eviction under this budget removed foreign extension UI in `tab`.
    pub fn note_evicted(&self, tab: TabId) {
        if self.tab == tab {
            self.evicted.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Whether any eviction under this budget removed foreign extension UI.
    pub fn evicted(&self) -> bool {
        self.evicted.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// How an agent tab is opened, kept with it for its life (and across relay restarts). Popups a tab opens inherit
/// these.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabOptions {
    /// A free-form label: the browser tab group's title, and a handle for closing several tabs at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Hosts or origins the tab may load; None for no allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_origins: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Keep the page focused between calls, for apps that pause while hidden.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_visible: bool,
    /// Never close the tab as idle: it stays until an agent closes it or the user does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_open: bool,
    /// The connected browser to open the tab in (an id or name `status` lists); defaults to the preferred browser or, if unset, the first connected one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    /// Open this one tab in a new background window. Not kept with the tab: popups and later tabs don't inherit it
    /// (later tabs with the same `group` follow it into that window instead).
    #[serde(skip)]
    pub new_window: bool,
    /// Open this one tab in the window another tab is in (its numeric or chosen id, as given). Not kept with the tab.
    #[serde(skip)]
    pub window_of: Option<String>,
    /// The URL this one new tab is about to load, for routing and checking it before the tab opens. Set only in code.
    /// Not kept with the tab.
    #[serde(skip)]
    pub initial_url: Option<String>,
}

impl TabOptions {
    /// The options for opening a tab, from a tool's arguments (navigate and tabs new share them).
    pub fn from_args(args: &Value) -> anyhow::Result<Self> {
        let text = |key: &str| -> anyhow::Result<Option<String>> {
            match args.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.trim().to_string()).filter(|t| !t.is_empty())),
                Some(other) => anyhow::bail!("{key} must be a string, not {other}"),
            }
        };
        let flag = |key: &str| -> anyhow::Result<bool> {
            match args.get(key) {
                None | Some(Value::Null) => Ok(false),
                Some(Value::Bool(value)) => Ok(*value),
                Some(other) => anyhow::bail!("{key} must be true or false, not {other}"),
            }
        };
        let allowed_origins = match args.get("allowedOrigins") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| anyhow::anyhow!("allowedOrigins must be an array of strings"))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
            ),
            Some(_) => anyhow::bail!("allowedOrigins must be an array of strings"),
        };
        Ok(Self {
            group: text("group")?,
            allowed_origins,
            read_only: flag("readOnly")?,
            keep_visible: flag("keepVisible")?,
            keep_open: flag("keepOpen")?,
            browser: text("browser")?,
            new_window: flag("newWindow")?,
            window_of: match args.get("windowOf") {
                None | Some(Value::Null) => None,
                Some(Value::Number(number)) => Some(number.to_string()),
                Some(Value::String(text)) => Some(text.trim().to_string()).filter(|t| !t.is_empty()),
                Some(other) => anyhow::bail!("windowOf must be a tab id (a number or a chosen id like `work-mail`), not {other}"),
            },
            initial_url: None,
        })
    }

    /// The option arguments `from_args` reads that the call gave, to refuse them where they don't apply.
    pub fn given(args: &Value) -> Vec<&'static str> {
        ["group", "allowedOrigins", "readOnly", "keepVisible", "keepOpen", "browser", "newWindow", "windowOf"]
            .into_iter()
            .filter(|key| args.get(*key).is_some_and(|v| !v.is_null()))
            .collect()
    }

    /// The JSON schema properties of the options for opening a tab.
    pub fn schema() -> serde_json::Map<String, Value> {
        let Value::Object(map) = serde_json::json!({
            "group": { "type": "string", "description": "When opening a tab: a label for it (and the popups it opens), e.g. the task's name. It is the tab group's title in the browser, and `tabs` can list or close a whole group at once. A new tab with a label opens in the window where that label's tabs are, also after the user moves them." },
            "allowedOrigins": { "type": "array", "items": { "type": "string" }, "description": "When opening a tab: hosts or origins it may load (example.com, *.example.com, https://app.example.com, http://localhost:3000). Navigations elsewhere are refused or sent back to about:blank; private and loopback addresses need an exact entry. Popups inherit it. It limits top-level navigations, not iframes or the requests a page makes." },
            "readOnly": { "type": "boolean", "description": "When opening a tab: only read it (snapshots, screenshots, page state); input and later navigation commands are refused, but `eval` and `webmcp` still run page JavaScript that can read, change and navigate the page, so it is not a data boundary." },
            "keepVisible": { "type": "boolean", "description": "When opening a tab: keep it focused to the page between calls, for apps that pause while hidden. Pages can notice." },
            "keepOpen": { "type": "boolean", "description": "When opening a tab: never close it as idle; it stays open until an agent closes it or the user does. Off by default." },
            "browser": { "type": "string", "description": "When opening a tab: which connected browser, by the id or name `status` lists. Omit to use the preferred browser (fails if offline), or the first connected browser if no preference is set." },
            "newWindow": { "type": "boolean", "description": "When opening a tab: open it in a new background window, when the user asks for a task in a new window. Give it a `group`: later tabs with that group open there too." },
            "windowOf": { "type": ["integer", "string"], "description": "When opening a tab: open it in the window this tab (one of yours or a lent one, by id) is in. Use it when the user names the window to continue in." },
        }) else {
            unreachable!()
        };
        map
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TabInfo {
    pub tab: TabId,
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub lent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "id")]
    pub chosen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opener: Option<TabId>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "lastUsed")]
    pub last_used: Option<String>,
    #[serde(default)]
    pub busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<HandoffInfo>,
    #[serde(flatten)]
    pub options: TabOptions,
}

impl TabInfo {
    /// A minimal `TabInfo` for tests and synthetic single-tab fixtures.
    pub fn simple(tab: TabId) -> Self {
        Self { tab, ..Self::default() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffInfo {
    #[serde(rename = "handoffId", default, skip_serializing_if = "String::is_empty")]
    pub handoff_id: String,
    pub message: String,
    #[serde(rename = "startedAt")]
    pub started_at: String,
}

/// Whether a tool call withdraws a waiting handoff (`handoff` with `action: "cancel"`) instead of waiting on the user.
pub fn is_handoff_cancel(name: &str, args: &Value) -> bool {
    name == "handoff" && args.get("action").and_then(Value::as_str) == Some("cancel")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffResult {
    /// "continued", "cancelled", "closed" or "timeout".
    pub outcome: String,
    pub note: Option<String>,
}

/// An MCP outputSchema for a tool's JSON object result. Kept loose on purpose: it tells agents what comes back, while
/// results may carry more keys than it lists.
pub fn output_schema(properties: Value, required: &[&str]) -> Value {
    let mut schema = serde_json::json!({ "type": "object", "properties": properties });
    if !required.is_empty() {
        schema["required"] = serde_json::json!(required);
    }
    schema
}

/// Where `value` breaks `schema`, for the subset output schemas use (`type`, `properties`, `required`, `items`), or
/// None when it conforms. Clients that validate structured content against the output schema reject such results.
pub fn schema_mismatch(schema: &Value, value: &Value) -> Option<String> {
    mismatch_at(schema, value, "")
}

fn mismatch_at(schema: &Value, value: &Value, path: &str) -> Option<String> {
    if let Some(expected) = schema.get("type") {
        let types: Vec<&str> = match expected {
            Value::String(t) => vec![t.as_str()],
            Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        let matches = |t: &str| match t {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "null" => value.is_null(),
            _ => true,
        };
        if !types.is_empty() && !types.iter().any(|t| matches(t)) {
            return Some(format!("{} must be {}, got {value}", if path.is_empty() { "the result" } else { path }, types.join(" or ")));
        }
    }
    if let Value::Object(object) = value {
        for key in schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                return Some(format!("{path}/{key} is required but missing"));
            }
        }
        if let Some(Value::Object(properties)) = schema.get("properties") {
            for (key, inner) in object {
                if let Some(problem) = properties.get(key).and_then(|s| mismatch_at(s, inner, &format!("{path}/{key}"))) {
                    return Some(problem);
                }
            }
        }
    }
    if let (Value::Array(items), Some(item_schema)) = (value, schema.get("items")) {
        for (i, item) in items.iter().enumerate() {
            if let Some(problem) = mismatch_at(item_schema, item, &format!("{path}/{i}")) {
                return Some(problem);
            }
        }
    }
    None
}

/// Why an action is refused on a tab opened with `readOnly`.
pub fn read_only_refusal(command: &str) -> String {
    format!(
        "browse blocked {command}: this tab is read-only. Read-only tabs can take snapshots and screenshots, read page information and subscribe to events. Open a tab without readOnly to interact with pages."
    )
}

/// What the harness host (relay) offers tools: tab registry, per-tab drivers, per-tab state, and user handoff.
#[async_trait]
pub trait Browser: Send + Sync {
    async fn open_tab(&self, url: Option<&str>, options: &TabOptions) -> anyhow::Result<TabInfo>;
    async fn tabs(&self) -> anyhow::Result<Vec<TabInfo>>;
    async fn close_tab(&self, tab: TabId) -> anyhow::Result<()>;
    /// Closes a tab [`Self::open_tab`] just returned, before anyone was told its id. Unlike `close_tab`, this may
    /// still work after the caller lost access to where that tab opened.
    async fn abandon_new_tab(&self, tab: TabId) -> anyhow::Result<()> {
        self.close_tab(tab).await
    }
    async fn tab_driver(&self, tab: TabId) -> anyhow::Result<Arc<dyn TabDriver>>;
    async fn state(&self, tab: TabId) -> anyhow::Result<Arc<TabState>>;
    async fn handoff(&self, tab: TabId, message: &str) -> anyhow::Result<HandoffResult>;
    /// Bring the tab and its window to the front. Browsers that can't return an error.
    async fn bring_to_front(&self, _tab: TabId) -> anyhow::Result<()> {
        anyhow::bail!("This browser doesn't support bringing a tab to the front")
    }
    async fn human_input(&self, _tab: TabId) -> bool {
        true
    }
    async fn connected_locally(&self, _tab: TabId) -> bool {
        false
    }
    /// Whether the user turned on the Labs feature `lab` (like "pdf") for the browser the tab is in. Off by default.
    async fn lab_enabled(&self, _tab: TabId, _lab: &str) -> bool {
        false
    }
    async fn read_only(&self, tab: TabId) -> bool;
    /// Whether agent input on `tab` should be refused right now (for example, while a handoff waits on the user).
    async fn check_input(&self, _tab: TabId, _action: &str) -> Result<(), String> {
        Ok(())
    }
    fn set_busy(&self, _tab: TabId, _key: &str, _busy: bool) {}
    fn resolve_tab(&self, value: &Value) -> anyhow::Result<TabId> {
        tab_arg(value)
    }
    /// Like [`Self::resolve_tab`], but also resolves a caller-chosen id whose browser is temporarily disconnected
    /// without waiting for reconnect (for `handoff` `cancel`).
    fn resolve_tab_for_cancel(&self, value: &Value) -> anyhow::Result<TabId> {
        self.resolve_tab(value)
    }
    /// The harness host's own handle behind this browser, for tools that host registered to downcast.
    fn host(&self) -> Option<&dyn Any> {
        None
    }
    /// Whether navigate may open URLs of `scheme` (lowercase, without `:`) beyond the usual web schemes.
    fn accepts_scheme(&self, _scheme: &str) -> bool {
        false
    }
    /// Called once before a tool opens a new tab, ahead of [`Self::accepts_scheme`] and [`Self::open_grace`], with the
    /// `browser` asked for and the URL as given. It may wait briefly for that browser to become available.
    async fn prepare_open(&self, _browser: Option<&str>, _url: Option<&str>) {}
    /// Extra time a call that opens a new tab gets for `open_tab`, given the `browser` asked for and the URL the tab
    /// will load.
    fn open_grace(&self, _browser: Option<&str>, _url: Option<&str>) -> Duration {
        Duration::ZERO
    }
}

/// Per-tab state tools keep between calls (snapshot refs, network capture, execute state, ...), keyed by type.
#[derive(Default)]
pub struct TabState(Mutex<HashMap<TypeId, Box<dyn Any + Send>>>);

impl TabState {
    pub async fn get_or_insert<T: Clone + Send + 'static>(&self, make: impl FnOnce() -> T) -> T {
        let mut map = self.0.lock().await;
        let key = TypeId::of::<T>();
        if let Some(value) = map.get(&key).and_then(|v| v.downcast_ref::<T>()) {
            return value.clone();
        }
        let value = make();
        map.insert(key, Box::new(value.clone()));
        value
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub browser: Arc<dyn Browser>,
    pub file_roots: Vec<std::path::PathBuf>,
}

impl ToolContext {
    pub async fn state(&self, tab: TabId) -> anyhow::Result<Arc<TabState>> {
        self.browser.state(tab).await
    }

    /// Refuses input actions on a read-only tab (unless `allow_read_only`) or while a handoff waits on the user.
    pub async fn check_input(&self, tab: TabId, action: &str, allow_read_only: bool) -> anyhow::Result<()> {
        if !allow_read_only && self.browser.read_only(tab).await {
            anyhow::bail!("{}", read_only_refusal(action));
        }
        self.browser.check_input(tab, action).await.map_err(anyhow::Error::msg)
    }
}

pub const MISSING_TAB: &str = "Pass `tab`: the id navigate (or tabs new) returned, or a chosen id like `work-mail`. To open a tab, call navigate with a url; tabs lists the tabs you can use.";

pub fn require_tab(args: &Value) -> anyhow::Result<TabId> {
    match args.get("tab") {
        None | Some(Value::Null) => anyhow::bail!(MISSING_TAB),
        Some(value) => tab_arg(value),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabArg {
    Id(TabId),
    Chosen(String),
}

pub fn tab_argument(value: &Value) -> anyhow::Result<TabArg> {
    match value {
        Value::Number(_) => match value.as_i64() {
            Some(tab) if tab >= 0 => Ok(TabArg::Id(tab)),
            _ => Err(invalid_tab_id(value)),
        },
        Value::String(text) => {
            if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
                let tab = text
                    .parse::<TabId>()
                    .map_err(|_| anyhow::anyhow!("tab id {text} is too large; browse's tab ids are 64-bit integers"))?;
                return Ok(TabArg::Id(tab));
            }
            let chosen = text.trim();
            if chosen.is_empty() {
                return Err(invalid_tab_id(value));
            }
            if chosen != text && chosen.bytes().all(|byte| byte.is_ascii_digit()) {
                anyhow::bail!("tab id {text:?} has spaces around it; pass the digits only");
            }
            if !valid_chosen_id(chosen) {
                anyhow::bail!("tab must be a numeric tab id (from navigate or tabs) or a chosen id like `work-mail` (lowercase letters, digits and dashes, starting with a letter), not {text:?}");
            }
            Ok(TabArg::Chosen(chosen.to_string()))
        }
        other => Err(invalid_tab_id(other)),
    }
}

fn invalid_tab_id(value: &Value) -> anyhow::Error {
    anyhow::anyhow!("tab must be a numeric tab id (from navigate or tabs) or a chosen id like `work-mail`, not {value}")
}

pub fn tab_arg(value: &Value) -> anyhow::Result<TabId> {
    match tab_argument(value)? {
        TabArg::Id(tab) => Ok(tab),
        TabArg::Chosen(chosen) => anyhow::bail!("`{chosen}` is a chosen tab id, and only the relay can resolve it to a tab; pass the numeric id navigate or tabs returned"),
    }
}

pub fn valid_chosen_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(first) = bytes.first() else { return false };
    bytes.len() <= 64
        && first.is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

pub fn tab_schema() -> Value {
    serde_json::json!({
        "type": ["integer", "string"],
        "description": "Tab id (a number or digit string) from navigate or tabs, or a chosen id like `work-mail`."
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Content {
    Text { text: String },
    Image { data: String, #[serde(rename = "mimeType")] mime_type: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: Vec<Content>,
    #[serde(rename = "isError", default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// MCP `structuredContent`: the result as an object, for tools that declare an `outputSchema`.
    #[serde(rename = "structuredContent", default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
}

impl ToolOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self { content: vec![Content::Text { text: text.into() }], is_error: false, structured_content: None }
    }
    pub fn error(text: impl Into<String>) -> Self {
        Self { content: vec![Content::Text { text: text.into() }], is_error: true, structured_content: None }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    /// MCP `outputSchema`: a tool with one returns `structuredContent` matching it on every successful call.
    #[serde(rename = "outputSchema", default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub name: String,
    pub arguments: Value,
}

pub const CLIENT_HEADER: &str = "OpenCode-Browser-Client";
/// The tools an MCP client asked for (`browse mcp --tools plain|execute|all`); OPENCODE_BROWSER_TOOLS on the relay wins.
pub const TOOLS_HEADER: &str = "OpenCode-Browser-Tools";
pub const CALL_HEADER: &str = "OpenCode-Browser-Call";
/// The [`SessionId`] of the agent session a call comes from.
pub const SESSION_HEADER: &str = "OpenCode-Browser-Session";

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn schema_mismatch_finds_wrong_types_and_missing_keys() {
        let schema = output_schema(
            json!({ "clicked": { "type": "string" }, "urlChanged": { "type": "object" }, "filled": { "type": "array", "items": { "type": "object" } } }),
            &["filled"],
        );
        assert_eq!(schema_mismatch(&schema, &json!({ "filled": [{}], "clicked": "a", "extra": 1 })), None);
        assert_eq!(schema_mismatch(&schema, &json!({ "filled": [], "clicked": { "x": 1 } })).as_deref(), Some(r#"/clicked must be string, got {"x":1}"#));
        assert_eq!(schema_mismatch(&schema, &json!({ "filled": [], "urlChanged": true })).as_deref(), Some("/urlChanged must be object, got true"));
        assert_eq!(schema_mismatch(&schema, &json!({ "clicked": "a" })).as_deref(), Some("/filled is required but missing"));
        assert_eq!(schema_mismatch(&schema, &json!({ "filled": [1] })).as_deref(), Some("/filled/0 must be object, got 1"));
        assert_eq!(schema_mismatch(&json!({ "type": "integer" }), &json!(1.5)).as_deref(), Some("the result must be integer, got 1.5"));
    }

    #[test]
    fn a_digit_only_string_is_the_number_it_spells() {
        assert_eq!(tab_argument(&json!("633559866")).unwrap(), TabArg::Id(633559866));
        assert_eq!(tab_argument(&json!(633559866)).unwrap(), TabArg::Id(633559866));
        assert_eq!(tab_arg(&json!("633559866")).unwrap(), 633559866);
        assert_eq!(tab_argument(&json!("007")).unwrap(), TabArg::Id(7));
    }

    #[test]
    fn a_chosen_id_stays_a_chosen_id() {
        assert_eq!(tab_argument(&json!("work-mail")).unwrap(), TabArg::Chosen("work-mail".into()));
        assert_eq!(tab_argument(&json!("  work-mail  ")).unwrap(), TabArg::Chosen("work-mail".into()));
        assert_eq!(tab_argument(&json!("b2")).unwrap(), TabArg::Chosen("b2".into()));
        assert!(tab_arg(&json!("work-mail")).is_err(), "only the relay resolves chosen ids");
    }

    #[test]
    fn invalid_tab_ids_are_refused() {
        for value in [
            json!(""),
            json!("   "),
            json!("12a"),
            json!("-5"),
            json!("+5"),
            json!(" 12 "),
            json!("1.5"),
            json!("99999999999999999999"),
            json!(1.5),
            json!(-5),
            json!(true),
            json!({}),
            json!([]),
        ] {
            assert!(tab_argument(&value).is_err(), "{value} must not be a tab id");
        }
        assert!(tab_argument(&json!("99999999999999999999")).unwrap_err().to_string().contains("too large"));
    }

    #[test]
    fn session_and_scope_ids_are_validated_when_parsed_or_deserialized() {
        let longest = "a".repeat(128);
        for id in ["s", "ses_01J-x.y:z", longest.as_str()] {
            assert_eq!(SessionId::parse(id).unwrap().as_str(), id);
            let session: SessionId = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(&session).unwrap(), json!(id));
            assert_eq!(id.parse::<ScopeId>().unwrap().to_string(), id);
        }
        let sessions: HashMap<SessionId, ScopeId> = serde_json::from_value(json!({ "ses_child": "ses_root" })).unwrap();
        assert_eq!(sessions.get("ses_child").map(ScopeId::as_str), Some("ses_root"));
        let too_long = "a".repeat(129);
        for id in ["", " a", "a b", "a/b", "a\n", "é", too_long.as_str()] {
            assert!(SessionId::parse(id).is_err() && ScopeId::parse(id).is_err(), "{id:?} must be refused");
            assert!(serde_json::from_value::<SessionId>(json!(id)).is_err());
            assert!(serde_json::from_value::<HashMap<SessionId, ScopeId>>(json!({ id: "root" })).is_err());
            assert!(serde_json::from_value::<HashMap<SessionId, ScopeId>>(json!({ "s": id })).is_err());
        }
        assert!(serde_json::from_value::<SessionId>(json!(7)).is_err());
    }

    #[test]
    fn initial_url_is_never_serialized_or_read_from_arguments() {
        let options = TabOptions { initial_url: Some("https://example.com/".into()), ..TabOptions::default() };
        assert_eq!(serde_json::to_value(&options).unwrap(), json!({}));
        let args = json!({ "initialUrl": "https://example.com/", "url": "https://example.com/" });
        assert_eq!(serde_json::from_value::<TabOptions>(args.clone()).unwrap().initial_url, None);
        assert_eq!(TabOptions::from_args(&args).unwrap().initial_url, None);
    }
}
