//! What browse-page keeps in a tab's state (`ToolContext::state`): its page model and its snapshot refs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use browse_core::{CallOptions, Evaluated, FrameId, Realm, Returns, TabId, ToolContext, World};

use crate::page::TabPage;
use crate::snapshot::RenderedEntry;

/// Where a snapshot ref lives.
#[derive(Debug, Clone)]
pub struct RefTarget {
    pub selector: String,
    pub role: String,
    pub name: Option<String>,
    /// Set when the element is inside an iframe: the frame and its document generation when the ref was captured.
    pub frame: Option<(String, u64)>,
}

#[derive(Debug, Clone)]
pub struct Baseline {
    pub tab: TabId,
    /// The main document the baseline was captured from; a cross-document navigation retires it, while same-document
    /// URL changes (pushState, hash) keep it.
    pub document: u64,
    pub signature: String,
    pub entries: Vec<RenderedEntry>,
}

/// Refs of the last aria-mode snapshot; they resolve through Playwright's aria-ref engine in each frame.
#[derive(Debug, Clone)]
pub struct AriaRefs {
    pub tab: TabId,
    pub main_generation: u64,
    pub ids: std::collections::HashSet<String>,
}

#[derive(Debug, Default)]
pub struct RefRegistry {
    pub tab: Option<TabId>,
    pub document: Option<u64>,
    pub selectors: HashMap<String, RefTarget>,
    pub latest: Option<Baseline>,
    pub baseline: Option<Baseline>,
    /// The last outline a tool result carried as `page` (the Labs feature `pageInResults`), until a snapshot
    /// replaces `baseline`: the next `page` shows what changed since whichever of the two came last.
    pub page_last: Option<Baseline>,
    /// The refs of `known_document`'s last complete snapshot and of the partial ones since (`within`, `find`,
    /// `maxItems`, truncated), oldest first, with each element's `ref_identity`: a full snapshot after a partial one
    /// gives the elements that one left out the refs they had, while a ref a complete snapshot dropped stays gone.
    pub known: Vec<(String, String)>,
    pub known_document: Option<(TabId, u64)>,
    pub next_ref: u64,
    pub frame_keys: HashMap<String, String>,
    pub next_frame_key: u64,
    pub aria: Option<AriaRefs>,
}

/// A safety limit on the refs partial snapshots add up; the oldest go first.
const MAX_KNOWN_REFS: usize = 10_000;

impl RefRegistry {
    /// The refs earlier snapshots of this document handed out, as (ref, identity), oldest first.
    pub fn known_refs(&self, tab: TabId, document: u64) -> &[(String, String)] {
        if self.known_document == Some((tab, document)) { &self.known } else { &[] }
    }

    /// Records a snapshot's refs: a complete snapshot (or another document) replaces the known refs, a partial one
    /// adds to them.
    pub fn remember_known(&mut self, tab: TabId, document: u64, entries: &[RenderedEntry], complete: bool) {
        if complete || self.known_document != Some((tab, document)) {
            self.known.clear();
            self.known_document = Some((tab, document));
        }
        let added: Vec<(String, String)> =
            entries.iter().filter_map(|entry| Some((entry.ref_id.clone()?, crate::snapshot::ref_identity(entry)?))).collect();
        let ids: std::collections::HashSet<&String> = added.iter().map(|(id, _)| id).collect();
        self.known.retain(|(id, _)| !ids.contains(id));
        self.known.extend(added);
        let excess = self.known.len().saturating_sub(MAX_KNOWN_REFS);
        self.known.drain(..excess);
    }

    pub fn frame_key(&mut self, frame: &str) -> String {
        if let Some(key) = self.frame_keys.get(frame) {
            return key.clone();
        }
        self.next_frame_key = self.next_frame_key.max(1);
        let key = format!("f{}", self.next_frame_key);
        self.next_frame_key += 1;
        self.frame_keys.insert(frame.to_string(), key.clone());
        key
    }
}

/// How many times one slot asks for the platform before leaving it unknown.
const MAX_PLATFORM_ATTEMPTS: u8 = 3;

struct Slot {
    driver: Arc<dyn browse_core::TabDriver>,
    page: tokio::sync::OnceCell<Arc<TabPage>>,
    platform_attempts: AtomicU8,
}

impl Slot {
    /// Reads the platform until it is known. A failed or blank read is tried again by a later call; an open dialog
    /// pauses the page, so it is skipped without using up an attempt.
    async fn read_platform(&self, page: &TabPage) {
        if page.platform().is_some() || page.dialog().is_some() {
            return;
        }
        let claimed = self.platform_attempts.try_update(Ordering::SeqCst, Ordering::SeqCst, |attempts| {
            (attempts < MAX_PLATFORM_ATTEMPTS).then_some(attempts + 1)
        });
        if claimed.is_ok()
            && let Some(platform) = platform(page).await
        {
            page.set_platform(platform);
        }
    }
}

pub struct PageTab {
    tab: TabId,
    slot: Mutex<Option<Arc<Slot>>>,
    pub refs: Mutex<RefRegistry>,
}

pub async fn tab(ctx: &ToolContext, tab: TabId) -> Result<Arc<PageTab>> {
    let state = ctx.state(tab).await?;
    Ok(state
        .get_or_insert(|| {
            Arc::new(PageTab { tab, slot: Mutex::new(None), refs: Mutex::new(RefRegistry::default()) })
        })
        .await)
}

/// The browser's `navigator.platform`, read with a one-line evaluate. A new tab is still at about:blank here, and the
/// navigation that follows discards that page, so this doesn't load the helpers into it.
async fn platform(page: &TabPage) -> Option<String> {
    let realm = Realm { frame: FrameId::from(page.main_frame()), world: World::Isolated };
    let options = CallOptions { returns: Returns::Json, await_promise: false, user_activation: false };
    let read = page.driver().evaluate(&realm, "navigator.platform", options);
    match tokio::time::timeout(std::time::Duration::from_secs(2), read).await {
        Ok(Ok(Ok(Evaluated::Json(serde_json::Value::String(platform))))) => Some(platform).filter(|platform| !platform.trim().is_empty()),
        _ => None,
    }
}

fn same_driver(a: &Arc<dyn browse_core::TabDriver>, b: &Arc<dyn browse_core::TabDriver>) -> bool {
    Arc::as_ptr(a) as *const () == Arc::as_ptr(b) as *const ()
}

impl PageTab {
    pub fn id(&self) -> TabId {
        self.tab
    }

    /// The tab's page model, attached on first use (and again when the driver attachment changed).
    pub async fn page(&self, ctx: &ToolContext) -> Result<Arc<TabPage>> {
        self.page_with_eviction(ctx, None).await
    }

    /// Like [`Self::page`], using `eviction` for the initial attach probe and returning an eviction-scoped view while
    /// always caching the plain, unscoped `TabPage` in `TabState`.
    pub async fn page_with_eviction(
        &self,
        ctx: &ToolContext,
        eviction: Option<&browse_core::EvictionBudget>,
    ) -> Result<Arc<TabPage>> {
        let tab = self.tab;
        let driver = ctx.browser.tab_driver(tab).await?;
        let slot = {
            let mut current = self.slot.lock().unwrap();
            let usable = current
                .as_ref()
                .filter(|slot| same_driver(&slot.driver, &driver) && slot.page.get().map(|page| page.alive()).unwrap_or(true))
                .cloned();
            match usable {
                Some(slot) => slot,
                None => {
                    let slot = Arc::new(Slot { driver: driver.clone(), page: tokio::sync::OnceCell::new(), platform_attempts: AtomicU8::new(0) });
                    *current = Some(slot.clone());
                    slot
                }
            }
        };
        let page = slot.page.get_or_try_init(|| TabPage::attach_with_eviction(tab, slot.driver.clone(), eviction)).await?;
        let scoped = page.scoped();
        let view = match eviction {
            Some(budget) => scoped.with_eviction(budget.clone()),
            None => scoped,
        };
        slot.read_platform(&view).await;
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
    use browse_core::testing::SingleTabBrowser;
    use serde_json::{Value, json};
    use tokio::sync::broadcast;

    /// A tab still at about:blank, as a new tab is before navigate loads its URL.
    struct BlankTab {
        sent: Mutex<Vec<(String, Value)>>,
        events: broadcast::Sender<CdpEvent>,
        platform: Mutex<&'static str>,
    }

    #[async_trait::async_trait]
    impl Cdp for BlankTab {
        async fn send(&self, method: &str, params: Value, _: Option<&str>) -> Result<Value, CdpError> {
            self.sent.lock().unwrap().push((method.to_string(), params));
            Ok(match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "main", "url": "about:blank", "loaderId": "l1" } } }),
                "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
                "Runtime.evaluate" => match self.sent.lock().unwrap().last().and_then(|(_, p)| p["expression"].as_str().map(str::to_string)).as_deref() {
                    Some("navigator.platform") => json!({ "result": { "type": "string", "value": *self.platform.lock().unwrap() } }),
                    Some(id) => json!({ "result": { "type": "object", "objectId": id } }),
                    None => json!({}),
                },
                _ => json!({}),
            })
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn a_new_tab_reads_the_platform_without_the_helpers() {
        let (cdp, ctx, tab) = blank("MacIntel");
        assert_eq!(tab.page(&ctx).await.unwrap().platform().as_deref(), Some("MacIntel"));
        let scripts: Vec<String> = cdp
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method.starts_with("Runtime."))
            .map(|(method, params)| format!("{method} {}", params["expression"].as_str().unwrap_or("")))
            .collect();
        assert_eq!(scripts, ["Runtime.evaluate navigator.platform"]);
    }

    fn blank(platform: &'static str) -> (Arc<BlankTab>, ToolContext, PageTab) {
        let cdp = Arc::new(BlankTab { sent: Mutex::new(Vec::new()), events: broadcast::channel(16).0, platform: Mutex::new(platform) });
        let ctx = ToolContext { browser: Arc::new(SingleTabBrowser::new(CdpTabDriver::new(cdp.clone()))), file_roots: Vec::new() };
        (cdp, ctx, PageTab { tab: 1, slot: Mutex::new(None), refs: Mutex::new(RefRegistry::default()) })
    }

    impl BlankTab {
        fn probes(&self) -> usize {
            self.sent.lock().unwrap().iter().filter(|(_, p)| p["expression"] == "navigator.platform").count()
        }

        async fn dialog(&self, page: &TabPage, open: bool) {
            let (method, params) = if open {
                ("Page.javascriptDialogOpening", json!({ "type": "alert", "message": "Hi", "url": "about:blank" }))
            } else {
                ("Page.javascriptDialogClosed", json!({ "result": true }))
            };
            self.events.send(CdpEvent { session_id: None, method: method.into(), params }).unwrap();
            let wait = std::time::Duration::from_secs(2);
            assert!(page.wait_until(wait, std::time::Duration::from_millis(5), |page| page.dialog().is_some() == open).await);
        }
    }

    #[tokio::test]
    async fn a_blank_platform_is_read_again_but_not_behind_a_dialog() {
        let (cdp, ctx, tab) = blank("  ");
        let page = tab.page(&ctx).await.unwrap();
        assert_eq!((page.platform(), cdp.probes()), (None, 1));
        *cdp.platform.lock().unwrap() = "MacIntel";
        cdp.dialog(&page, true).await;
        for _ in 0..MAX_PLATFORM_ATTEMPTS {
            assert_eq!((tab.page(&ctx).await.unwrap().platform(), cdp.probes()), (None, 1));
        }
        cdp.dialog(&page, false).await;
        assert_eq!(tab.page(&ctx).await.unwrap().platform().as_deref(), Some("MacIntel"));
        tab.page(&ctx).await.unwrap();
        assert_eq!(cdp.probes(), 2, "a known platform isn't read again");
    }

    #[tokio::test]
    async fn reading_the_platform_gives_up_after_three_attempts() {
        let (cdp, ctx, tab) = blank("");
        for _ in 0..5 {
            assert_eq!(tab.page(&ctx).await.unwrap().platform(), None);
        }
        assert_eq!(cdp.probes(), 3);
    }

    #[tokio::test]
    async fn concurrent_page_views_keep_transient_handles_separate_and_reap_dropped_ones() {
        let (cdp, ctx, tab) = blank("MacIntel");
        let first = tab.page(&ctx).await.unwrap();
        let second = tab.page(&ctx).await.unwrap();
        let realm = Realm { frame: FrameId::from(first.main_frame()), world: World::Isolated };
        let opts = CallOptions { returns: Returns::Ref, await_promise: false, user_activation: false };
        let make = |id: &'static str| {
            let page = first.clone();
            let realm = realm.clone();
            async move {
                match page.driver().evaluate(&realm, id, opts).await.unwrap().unwrap() {
                    Evaluated::Object(handle) | Evaluated::Node(handle) => handle,
                    other => panic!("expected remote handle, got {other:?}"),
                }
            }
        };
        let released = || -> Vec<String> {
            cdp.sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(method, _)| method == "Runtime.releaseObject")
                .filter_map(|(_, params)| params["objectId"].as_str().map(str::to_string))
                .collect()
        };

        first.track_transient(make("obj-1").await);
        second.track_transient(make("obj-2").await);

        // Finishing `second` must not release `first`'s live handle.
        second.release().await;
        assert_eq!(released(), ["obj-2"]);

        // Dropping `first` without calling `release()` (e.g. cancellation) defers its handle to the next release.
        drop(first);
        second.release().await;
        assert_eq!(released(), ["obj-2", "obj-1"]);
    }

    /// Refs a partial snapshot left out stay known, each once with its latest identity; a complete snapshot or
    /// another document starts over, so a ref a complete snapshot dropped is never handed out again.
    #[test]
    fn known_refs_bridge_partial_snapshots_only() {
        let entry = |id: &str, name: &str| crate::snapshot::RenderedEntry {
            selector: Some(format!("#{name}")),
            role: Some("button".into()),
            identity_name: Some(name.into()),
            ref_id: Some(id.into()),
            ..Default::default()
        };
        let ids = |refs: &RefRegistry, document: u64| -> Vec<String> { refs.known_refs(1, document).iter().map(|(id, _)| id.clone()).collect() };
        let mut refs = RefRegistry::default();
        refs.remember_known(1, 1, &[entry("e1", "Apply"), entry("e2", "Archive"), entry("e3", "Delete")], true);
        refs.remember_known(1, 1, &[entry("e1", "Apply")], false);
        assert_eq!(ids(&refs, 1), ["e2", "e3", "e1"]);
        // A complete snapshot without Archive drops e2: a later lookalike can't get it back.
        refs.remember_known(1, 1, &[entry("e1", "Apply"), entry("e3", "Delete")], true);
        assert_eq!(ids(&refs, 1), ["e1", "e3"]);
        assert!(refs.known_refs(1, 1).iter().all(|(id, _)| id != "e2"));
        assert!(refs.known_refs(1, 2).is_empty());
        refs.remember_known(1, 2, &[entry("e4", "Apply")], false);
        assert!(refs.known_refs(1, 1).is_empty());
        assert_eq!(ids(&refs, 2), ["e4"]);
    }
}
