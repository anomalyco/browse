use std::sync::Mutex;

use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
use browse_core::{HandoffResult, TabDriver, TabState};
use tokio::sync::broadcast;

use super::*;

/// A new tab that loads whatever it is asked for at once.
struct LoadsTab {
    events: broadcast::Sender<CdpEvent>,
    url: Mutex<String>,
}

#[async_trait]
impl Cdp for LoadsTab {
    async fn send(&self, method: &str, params: Value, _: Option<&str>) -> std::result::Result<Value, CdpError> {
        let frame = |url: &str| json!({ "id": "main", "url": url, "loaderId": format!("loader-{url}") });
        Ok(match method {
            "Page.getFrameTree" => json!({ "frameTree": { "frame": frame(&self.url.lock().unwrap()) } }),
            "Page.navigate" => {
                let url = params["url"].as_str().unwrap();
                *self.url.lock().unwrap() = url.into();
                let loader = format!("loader-{url}");
                let emit = |method: &str, params| {
                    let _ = self.events.send(CdpEvent { method: method.into(), params, session_id: None });
                };
                emit("Page.frameNavigated", json!({ "frame": frame(url) }));
                for name in ["DOMContentLoaded", "load"] {
                    emit("Page.lifecycleEvent", json!({ "frameId": "main", "loaderId": loader, "name": name }));
                }
                json!({ "frameId": "main", "loaderId": loader })
            }
            "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
            "Runtime.evaluate" => json!({ "result": { "type": "string", "value": "MacIntel" } }),
            _ => json!({}),
        })
    }

    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum AfterOpen {
    Loads,
    Hangs,
    Fails,
    /// Another extension's UI covers the page; the tab shows this URL (None: the tab is gone).
    Covered(Option<&'static str>),
}

/// The `browser` and URL of each time something was asked.
type Asked = Mutex<Vec<(Option<String>, Option<String>)>>;

/// A browser that opens tab 7 and records what navigate asked of it.
struct Opener {
    then: AfterOpen,
    open_takes: Duration,
    grace: Duration,
    /// Accepts artifact: only once asked to prepare.
    late: bool,
    driver: Arc<dyn TabDriver>,
    state: Arc<TabState>,
    opened: Mutex<Vec<Option<String>>>,
    asked_grace: Asked,
    prepared: Asked,
    closed: Mutex<Vec<TabId>>,
}

impl Opener {
    fn new(then: AfterOpen) -> Self {
        let cdp = Arc::new(LoadsTab { events: broadcast::channel(16).0, url: Mutex::new("about:blank".into()) });
        Self {
            then,
            open_takes: Duration::ZERO,
            grace: Duration::ZERO,
            late: false,
            prepared: Mutex::default(),
            driver: CdpTabDriver::new(cdp),
            state: Arc::default(),
            opened: Mutex::default(),
            asked_grace: Mutex::default(),
            closed: Mutex::default(),
        }
    }

    async fn closed(&self) -> Vec<TabId> {
        // Cleanup after a dropped call runs in a task of its own.
        tokio::task::yield_now().await;
        self.closed.lock().unwrap().clone()
    }
}

#[async_trait]
impl Browser for Opener {
    async fn open_tab(&self, _url: Option<&str>, options: &TabOptions) -> Result<TabInfo> {
        self.opened.lock().unwrap().push(options.initial_url.clone());
        tokio::time::sleep(self.open_takes).await;
        Ok(TabInfo::simple(7))
    }
    async fn tabs(&self) -> Result<Vec<TabInfo>> {
        match self.then {
            AfterOpen::Covered(url) => Ok(url.map(|url| TabInfo { url: url.into(), ..TabInfo::simple(7) }).into_iter().collect()),
            _ => Ok(vec![TabInfo::simple(7)]),
        }
    }
    async fn close_tab(&self, _tab: TabId) -> Result<()> {
        unreachable!("new tabs are abandoned")
    }
    async fn abandon_new_tab(&self, tab: TabId) -> Result<()> {
        self.closed.lock().unwrap().push(tab);
        Ok(())
    }
    async fn tab_driver(&self, _tab: TabId) -> Result<Arc<dyn TabDriver>> {
        match self.then {
            AfterOpen::Loads => Ok(self.driver.clone()),
            AfterOpen::Hangs => std::future::pending().await,
            AfterOpen::Fails => bail!("the tab went away"),
            AfterOpen::Covered(_) => Err(browse_core::DriverError::ProtectedUi { message: "covered".into(), interrupted: false }.into()),
        }
    }
    async fn state(&self, _tab: TabId) -> Result<Arc<TabState>> {
        Ok(self.state.clone())
    }
    async fn handoff(&self, _tab: TabId, _message: &str) -> Result<HandoffResult> {
        unreachable!()
    }
    async fn read_only(&self, _tab: TabId) -> bool {
        false
    }
    async fn prepare_open(&self, browser: Option<&str>, url: Option<&str>) {
        self.prepared.lock().unwrap().push((browser.map(Into::into), url.map(Into::into)));
    }
    fn accepts_scheme(&self, scheme: &str) -> bool {
        if self.late {
            return !self.prepared.lock().unwrap().is_empty();
        }
        // navigate asks only about artifact:.
        scheme == "artifact" || scheme == "mailto" || scheme == "javascript"
    }
    fn open_grace(&self, browser: Option<&str>, url: Option<&str>) -> Duration {
        self.asked_grace.lock().unwrap().push((browser.map(Into::into), url.map(Into::into)));
        self.grace
    }
}

async fn call(browser: &Arc<Opener>, args: Value) -> ToolOutput {
    let ctx = ToolContext { browser: browser.clone(), file_roots: Vec::new() };
    tools().into_iter().find(|tool| tool.spec().name == "navigate").unwrap().call(ctx, args).await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_new_tab_closes_when_its_navigate_call_is_dropped() {
    for read_only in [false, true] {
        let browser = Arc::new(Opener::new(AfterOpen::Hangs));
        let args = json!({ "url": "https://example.com/", "readOnly": read_only });
        assert!(tokio::time::timeout(Duration::from_secs(1), call(&browser, args.clone())).await.is_err());
        assert_eq!(browser.closed().await, [7], "cancelled");
        assert!(call(&browser, args).await.is_error);
        assert_eq!(browser.closed().await, [7, 7], "out of time");
    }
}

#[tokio::test(start_paused = true)]
async fn a_finished_navigate_call_keeps_or_closes_its_new_tab_once() {
    for read_only in [false, true] {
        let browser = Arc::new(Opener::new(AfterOpen::Loads));
        let out = call(&browser, json!({ "url": "example.com/", "readOnly": read_only })).await;
        assert!(!out.is_error, "{out:?}");
        assert_eq!(*browser.opened.lock().unwrap(), [Some("https://example.com/".to_string())]);
        assert!(browser.closed().await.is_empty());

        let browser = Arc::new(Opener::new(AfterOpen::Fails));
        assert!(call(&browser, json!({ "url": "example.com/", "readOnly": read_only })).await.is_error);
        assert_eq!(browser.closed().await, [7]);
    }
}

#[tokio::test(start_paused = true)]
async fn open_grace_extends_only_a_navigate_that_opens_a_tab() {
    let slow = |grace| Arc::new(Opener { open_takes: Duration::from_secs(50), grace, ..Opener::new(AfterOpen::Loads) });
    let args = json!({ "url": "  artifact://report", "browser": " in-app ", "readOnly": true });
    assert!(call(&slow(Duration::ZERO), args.clone()).await.is_error);
    let browser = slow(Duration::from_secs(60));
    let out = call(&browser, args).await;
    assert!(!out.is_error, "{out:?}");
    let out = call(&browser, json!({ "tab": 7, "url": "ARTIFACT://report" })).await;
    assert!(!out.is_error, "{out:?}");
    assert_eq!(*browser.asked_grace.lock().unwrap(), [(Some("in-app".to_string()), Some("artifact://report".to_string()))]);
}

#[tokio::test(start_paused = true)]
async fn a_covered_new_tab_stays_open_only_while_it_shows_a_page() {
    for read_only in [false, true] {
        for (url, closed) in [(Some("https://example.com/"), vec![]), (Some("about:blank"), vec![7]), (None, vec![])] {
            let browser = Arc::new(Opener::new(AfterOpen::Covered(url)));
            let out = call(&browser, json!({ "url": "https://example.com/", "readOnly": read_only })).await;
            assert_eq!(out.is_error, url != Some("https://example.com/"), "{out:?}");
            assert_eq!(browser.closed().await, closed, "{url:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn only_artifact_urls_are_up_to_the_browser() {
    let browser = Arc::new(Opener::new(AfterOpen::Loads));
    for url in ["mailto:a@b.c", "javascript:alert(1)"] {
        assert!(call(&browser, json!({ "url": url })).await.is_error, "{url}");
    }
    assert!(browser.opened.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_read_only_tab_that_wont_attach_is_closed() {
    let browser = Arc::new(Opener::new(AfterOpen::Fails));
    let out = call(&browser, json!({ "url": "https://example.com/", "readOnly": true })).await;
    assert!(out.is_error, "{out:?}");
    assert_eq!(browser.opened.lock().unwrap().len(), 1);
    // Closed before the call answered.
    assert_eq!(*browser.closed.lock().unwrap(), [7]);
}

#[tokio::test(start_paused = true)]
async fn the_browser_gets_ready_once_before_anything_else_is_asked() {
    let browser = Arc::new(Opener { late: true, ..Opener::new(AfterOpen::Loads) });
    let out = call(&browser, json!({ "url": " artifact://report", "readOnly": true })).await;
    assert!(!out.is_error, "{out:?}");
    let asked = (None, Some("artifact://report".to_string()));
    assert_eq!(*browser.asked_grace.lock().unwrap(), [asked]);
    assert_eq!(*browser.prepared.lock().unwrap(), [(None, Some(" artifact://report".to_string()))]);
    call(&browser, json!({ "tab": 7, "url": "https://example.com/" })).await;
    assert_eq!(browser.prepared.lock().unwrap().len(), 1, "an open tab needs no preparing");
}
