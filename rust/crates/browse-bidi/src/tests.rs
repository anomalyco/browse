//! Driver behavior against a scripted fake browser.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use browse_core::{
    CallOptions, CloseReason, DialogKind, DriverError, Evaluated, FrameId, LoadState, PageEvent, Realm, Returns,
    TabDriver, TabOptions, TargetId, WindowPlacement, World,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::{BiDiError, BiDiEvent, BiDiTabDriver, BiDiTransport};

type Handler = Box<dyn Fn(&str, &Value) -> Option<Result<Value, BiDiError>> + Send + Sync>;

/// Answers commands with `handler` (None: never answers) and records them.
struct Fake {
    events: Mutex<Option<broadcast::Sender<BiDiEvent>>>,
    sent: Mutex<Vec<(String, Value)>>,
    handler: Handler,
    tree: Mutex<Value>,
}

impl Fake {
    fn new(handler: impl Fn(&str, &Value) -> Option<Result<Value, BiDiError>> + Send + Sync + 'static) -> Arc<Fake> {
        Arc::new(Fake {
            events: Mutex::new(Some(broadcast::channel(256).0)),
            sent: Mutex::default(),
            handler: Box::new(handler),
            tree: Mutex::new(json!([{ "context": "top", "url": "http://a/", "parent": null, "children": [
                { "context": "child", "url": "http://b/", "children": [] }
            ] }])),
        })
    }

    /// Replaces the top-level contexts `browsingContext.getTree` reports.
    fn set_tree(&self, contexts: Value) {
        *self.tree.lock().unwrap() = contexts;
    }

    fn emit(&self, method: &str, params: Value) {
        if let Some(sender) = self.events.lock().unwrap().as_ref() {
            let _ = sender.send(BiDiEvent { method: method.into(), params });
        }
    }

    /// Ends the event stream, as a closed socket does.
    fn close(&self) {
        self.events.lock().unwrap().take();
    }

    fn sent(&self, method: &str) -> Vec<Value> {
        self.sent.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
    }
}

#[async_trait]
impl BiDiTransport for Fake {
    async fn send(&self, method: &str, params: Value) -> Result<Value, BiDiError> {
        self.send_detached(method, params)?.await
    }

    fn send_detached(
        &self,
        method: &str,
        params: Value,
    ) -> Result<crate::transport::BiDiReply, BiDiError> {
        self.sent.lock().unwrap().push((method.to_string(), params.clone()));
        let reply = match method {
            "session.subscribe" => Some(Ok(json!({ "subscription": "sub-1" }))),
            "browsingContext.getTree" => Some(Ok(json!({ "contexts": self.tree.lock().unwrap().clone() }))),
            _ => (self.handler)(method, &params),
        };
        match reply {
            Some(result) => Ok(Box::pin(std::future::ready(result))),
            None => Ok(Box::pin(std::future::pending())),
        }
    }

    fn events(&self) -> broadcast::Receiver<BiDiEvent> {
        match self.events.lock().unwrap().as_ref() {
            Some(sender) => sender.subscribe(),
            None => broadcast::channel(1).1,
        }
    }
}

fn command(error: &str, message: &str) -> BiDiError {
    BiDiError::Command { error: error.into(), message: message.into() }
}

async fn attach(fake: &Arc<Fake>) -> Arc<BiDiTabDriver> {
    BiDiTabDriver::attach(fake.clone(), TargetId::from("top")).await.unwrap()
}

async fn next(events: &mut broadcast::Receiver<PageEvent>) -> PageEvent {
    tokio::time::timeout(Duration::from_secs(2), events.recv()).await.expect("an event").unwrap()
}

#[tokio::test]
async fn attach_reads_the_frame_tree_and_subscribes() {
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab = attach(&fake).await;
    let frames = tab.frames().await.unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].id, FrameId::from("top"));
    assert_eq!(frames[1].parent, Some(FrameId::from("top")));
    assert_eq!(frames[1].url, "http://b/");
    assert_ne!(frames[0].document, frames[1].document);
    let subscribe = &fake.sent("session.subscribe")[0];
    assert_eq!(subscribe["contexts"], json!(["top"]));
    assert!(subscribe["events"].as_array().unwrap().contains(&json!("browsingContext")));
}

#[tokio::test]
async fn attach_unsubscribes_when_tree_omits_top() {
    for contexts in [json!([]), json!([{ "context": "other", "url": "http://a/", "children": [] }])] {
        let fake = Fake::new(|_, _| Some(Ok(json!({}))));
        fake.set_tree(contexts);
        let result = BiDiTabDriver::attach(fake.clone(), TargetId::from("top")).await;
        assert!(matches!(result, Err(DriverError::Closed(CloseReason::Closed))));
        assert_eq!(fake.sent("session.unsubscribe"), [json!({ "subscriptions": ["sub-1"] })]);
    }
}

#[tokio::test]
async fn lifecycle_events_become_page_events() {
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab = attach(&fake).await;
    let mut events = tab.events();
    let before = tab.frames().await.unwrap()[0].document;

    fake.emit("browsingContext.navigationStarted", json!({ "context": "top", "navigation": "n1", "url": "http://c/" }));
    assert!(matches!(next(&mut events).await, PageEvent::NavigationStarted { navigation: Some(n), .. } if n.as_str() == "n1"));
    fake.emit("browsingContext.contextDestroyed", json!({ "context": "child", "parent": "top" }));
    assert!(matches!(next(&mut events).await, PageEvent::FrameDetached(f) if f.as_str() == "child"));
    fake.emit("browsingContext.navigationCommitted", json!({ "context": "top", "navigation": "n1", "url": "about:neterror?e=dnsNotFound&u=http%3A//c/&c=UTF-8" }));
    let document = match next(&mut events).await {
        PageEvent::Committed { document, url, navigation, .. } => {
            assert_eq!(url, "http://c/");
            assert_eq!(navigation.unwrap().as_str(), "n1");
            document
        }
        other => panic!("{other:?}"),
    };
    assert!(document > before);
    fake.emit("browsingContext.domContentLoaded", json!({ "context": "top", "navigation": "n1" }));
    assert!(matches!(next(&mut events).await, PageEvent::Loaded { state: LoadState::DomContentLoaded, document: d, .. } if d == document));
    fake.emit("browsingContext.contextCreated", json!({ "context": "kid", "parent": "top", "url": "about:blank" }));
    assert!(matches!(next(&mut events).await, PageEvent::FrameAttached(f) if f.id.as_str() == "kid"));
    fake.emit("browsingContext.historyUpdated", json!({ "context": "top", "url": "http://c/pushed" }));
    assert!(matches!(next(&mut events).await, PageEvent::UrlChanged { url, .. } if url == "http://c/pushed"));
    fake.emit("browsingContext.contextCreated", json!({ "context": "popup", "parent": null, "originalOpener": "top", "url": "about:blank" }));
    assert!(matches!(next(&mut events).await, PageEvent::PopupOpened { .. }));
    fake.emit("browsingContext.navigationStarted", json!({ "context": "top", "navigation": "n2", "url": "http://d/" }));
    next(&mut events).await;
    fake.emit("browsingContext.downloadWillBegin", json!({ "context": "top", "navigation": "n2", "url": "http://d/" }));
    assert!(matches!(next(&mut events).await, PageEvent::NavigationAborted { .. }));
    fake.emit("browsingContext.contextDestroyed", json!({ "context": "top", "parent": null }));
    assert!(matches!(next(&mut events).await, PageEvent::Closed(CloseReason::Closed)));
    assert!(matches!(tab.frames().await, Err(DriverError::Closed(CloseReason::Closed))));
}

#[tokio::test]
async fn dialogs_are_answered_in_the_frame_that_opened_them() {
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab = attach(&fake).await;
    let mut events = tab.events();
    fake.emit(
        "browsingContext.userPromptOpened",
        json!({ "context": "child", "type": "prompt", "message": "Name?", "defaultValue": "Dax", "handler": "ignore" }),
    );
    match next(&mut events).await {
        PageEvent::DialogOpened(dialog) => {
            assert_eq!(dialog.kind, DialogKind::Prompt);
            assert_eq!(dialog.default_prompt, "Dax");
            assert_eq!(dialog.url, "http://b/");
        }
        other => panic!("{other:?}"),
    }
    tab.answer_dialog(true, Some("Zed")).await.unwrap();
    let answered = &fake.sent("browsingContext.handleUserPrompt")[0];
    assert_eq!(answered["context"], "child");
    assert_eq!(answered["userText"], "Zed");
}

#[tokio::test]
async fn a_dialog_closes_after_its_frame_is_destroyed() {
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab = attach(&fake).await;
    let mut events = tab.events();
    fake.emit("browsingContext.userPromptOpened", json!({ "context": "child", "type": "alert", "message": "hi", "handler": "ignore" }));
    assert!(matches!(next(&mut events).await, PageEvent::DialogOpened(_)));
    // Firefox's order when a script removes the frame while its prompt is open.
    fake.emit("browsingContext.contextDestroyed", json!({ "context": "child", "parent": "top" }));
    assert!(matches!(next(&mut events).await, PageEvent::FrameDetached(f) if f.as_str() == "child"));
    fake.emit("browsingContext.userPromptClosed", json!({ "context": "child", "accepted": true }));
    assert!(matches!(next(&mut events).await, PageEvent::DialogClosed { accepted: true }));
    fake.emit("browsingContext.userPromptOpened", json!({ "context": "top", "type": "alert", "message": "next", "handler": "ignore" }));
    assert!(matches!(next(&mut events).await, PageEvent::DialogOpened(dialog) if dialog.message == "next"), "the next prompt is reported");
}

#[tokio::test]
async fn awaited_scripts_end_when_their_document_goes_away() {
    // Firefox never answers a call awaiting a promise once its document navigated away.
    let fake = Fake::new(|method, _| match method {
        "script.evaluate" | "script.callFunction" => None,
        _ => Some(Ok(json!({}))),
    });
    let tab = attach(&fake).await;
    let realm = Realm { frame: FrameId::from("top"), world: World::Isolated };
    let opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };
    let pending = tab.evaluate(&realm, "new Promise(() => {})", opts);
    let navigate = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        fake.emit("browsingContext.navigationCommitted", json!({ "context": "top", "navigation": "n1", "url": "http://c/" }));
    };
    let (result, _) = tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(pending, navigate) }).await.unwrap();
    assert!(matches!(result, Err(DriverError::Stale)), "{result:?}");
    let sent = &fake.sent("script.evaluate")[0];
    let sandbox = crate::sandbox_name();
    assert_ne!(sandbox, "__browse");
    assert!(sandbox.starts_with("__b"), "{sandbox}");
    assert_eq!(sent["target"], json!({ "context": "top", "sandbox": sandbox }));
    assert_eq!(sent["resultOwnership"], "none");
}

#[tokio::test]
async fn refs_encode_nodes_and_objects_and_go_stale_without_a_round_trip() {
    let fake = Fake::new(|method, params| match method {
        "script.evaluate" if params["resultOwnership"] == "root" => {
            Some(Ok(json!({ "type": "success", "result": { "type": "node", "sharedId": "s1", "handle": "h1" } })))
        }
        "script.callFunction" => Some(Ok(json!({ "type": "success", "result": { "type": "string", "value": "ok" } }))),
        _ => Some(Ok(json!({}))),
    });
    let tab = attach(&fake).await;
    let realm = Realm { frame: FrameId::from("top"), world: World::Isolated };
    let node = match tab.evaluate(&realm, "document.body", CallOptions { returns: Returns::Ref, ..CallOptions::default() }).await {
        Ok(Ok(Evaluated::Node(node))) => node,
        other => panic!("{other:?}"),
    };
    let main = tab.adopt(&node, World::Main).await.unwrap();
    assert_eq!(main.world, World::Main);
    let called = tab
        .call(&browse_core::Receiver::Ref(main.clone()), "function () { return 1 }", &[browse_core::Arg::Ref(node.clone())], CallOptions::default())
        .await;
    assert!(matches!(called, Ok(Ok(Evaluated::Json(v))) if v == "ok"));
    let sent = &fake.sent("script.callFunction")[0];
    assert_eq!(sent["this"], json!({ "sharedId": "s1" }));
    assert_eq!(sent["arguments"], json!([{ "sharedId": "s1" }]));
    assert_eq!(sent["target"], json!({ "context": "top" }));

    tab.release(vec![node.clone()]).await;
    let disowned = &fake.sent("script.disown")[0];
    assert_eq!(disowned["handles"], json!(["h1"]));

    fake.emit("browsingContext.navigationCommitted", json!({ "context": "top", "navigation": "n1", "url": "http://c/" }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let calls = fake.sent("script.callFunction").len();
    let stale = tab.call(&browse_core::Receiver::Ref(node), "function () {}", &[], CallOptions::default()).await;
    assert!(matches!(stale, Err(DriverError::Stale)));
    assert_eq!(fake.sent("script.callFunction").len(), calls, "no round-trip for a stale ref");
}

#[tokio::test]
async fn commands_map_errors_by_code() {
    let fake = Fake::new(|method, _| match method {
        "browsingContext.traverseHistory" => Some(Err(command("no such history entry", "delta 5"))),
        "browsingContext.navigate" => Some(Err(command("unknown error", "Error: NS_BINDING_ABORTED"))),
        "network.getData" => Some(Err(command("no such network data", ""))),
        "input.setFiles" => Some(Err(command("unsupported operation", "Failed to add file"))),
        "browsingContext.handleUserPrompt" => Some(Err(command("no such alert", ""))),
        "emulation.setMediaFeaturesOverride" => Some(Err(command("unsupported operation", "prefers-reduced-motion"))),
        _ => Some(Ok(json!({}))),
    });
    let tab = attach(&fake).await;
    assert!(!tab.traverse_history(5).await.unwrap());
    assert!(matches!(
        tab.navigate("http://x/", None).await,
        Err(DriverError::Navigation(error)) if error.kind == browse_core::NavigationErrorKind::Aborted
    ));
    assert_eq!(tab.capture().body(&browse_core::RequestId::from("r"), browse_core::BodyKind::Response).await.unwrap(), None);
    let input = browse_core::RemoteRef::new(FrameId::from("top"), World::Isolated, tab.frames().await.unwrap()[0].document, "n:s");
    assert!(matches!(tab.set_files(&input, &["/nope".into()]).await, Err(DriverError::Refused(_))));
    assert!(matches!(tab.answer_dialog(true, None).await, Err(DriverError::NoDialog)));
    let media = browse_core::MediaOverride {
        media: String::new(),
        features: vec![browse_core::MediaFeature { name: "prefers-reduced-motion".into(), value: "reduce".into() }],
    };
    assert!(matches!(tab.emulate(browse_core::Emulation::Media(media)).await, Err(DriverError::Unsupported(_))));
    let print = browse_core::MediaOverride { media: "print".into(), features: vec![] };
    assert!(matches!(tab.emulate(browse_core::Emulation::Media(print)).await, Err(DriverError::Unsupported(_))));
    assert!(matches!(tab.emulate(browse_core::Emulation::Touch(Some(5))).await, Err(DriverError::Unsupported(_))));
    // reload never passes ignoreCache, which Firefox refuses.
    tab.reload(true).await.unwrap();
    assert!(fake.sent("browsingContext.reload")[0].get("ignoreCache").is_none());
    assert_eq!(fake.sent("network.setCacheBehavior")[0]["cacheBehavior"], "bypass");
}

#[tokio::test]
async fn a_closed_connection_closes_the_tab() {
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab = attach(&fake).await;
    let mut events = tab.events();
    fake.close();
    assert!(matches!(next(&mut events).await, PageEvent::Closed(CloseReason::BrowserDisconnected)));
}


#[tokio::test]
async fn a_javascript_url_is_refused_without_asking_the_browser() {
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab = attach(&fake).await;
    assert!(matches!(tab.navigate("  JavaScript:alert(1)", None).await, Err(DriverError::Refused(_))));
    assert!(fake.sent("browsingContext.navigate").is_empty(), "Firefox never answers it");
}

#[tokio::test]
async fn closing_the_last_tab_blanks_it_instead() {
    use browse_core::BrowserDriver;
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let info = browse_core::DriverInfo {
        id: "bidi+ws".into(),
        name: "WebDriver BiDi".into(),
        protocol: "webdriver-bidi".into(),
        transport: "ws".into(),
        browser: "firefox".into(),
    };
    let driver = crate::BiDiBrowserDriver::new(info, fake.clone()).await.unwrap();
    driver.close(&TargetId::from("top")).await.unwrap();
    assert!(fake.sent("browsingContext.close").is_empty(), "closing the last tab would quit Firefox");
    let navigated = fake.sent("browsingContext.navigate");
    assert_eq!(navigated.len(), 1);
    assert_eq!(navigated[0]["url"], "about:blank");
    assert_eq!(fake.sent("browsingContext.getTree")[0]["maxDepth"], 0);
    // A tab that is already gone has nothing to close.
    driver.close(&TargetId::from("gone")).await.unwrap();
    assert!(fake.sent("browsingContext.close").is_empty());
    BrowserDriver::shutdown(driver.as_ref()).await;
    assert_eq!(fake.sent("session.unsubscribe").len(), 1);
}

#[tokio::test]
async fn successful_quit_suppresses_session_cleanup_and_late_tab_commands() {
    use browse_core::BrowserDriver;
    use futures_util::FutureExt;

    for reply in [Ok(json!({})), Err(BiDiError::Closed)] {
        let fake = Fake::new(move |method, _| Some(if method == "browser.close" { reply.clone() } else { Ok(json!({})) }));
        let (client, mut messages) = crate::transport::recording_client();
        let driver = crate::BiDiBrowserDriver::start(driver_info(), fake.clone(), Some(client.clone())).await.unwrap();
        driver.quit().await.unwrap();
        // An attached tab can still hold the client and try to unsubscribe on drop.
        let late = client.send("session.unsubscribe", json!({ "subscriptions": ["tab"] })).now_or_never();
        assert!(matches!(late, Some(Err(BiDiError::Closed))));
        drop(driver);
        drop(client);
        assert_eq!(fake.sent("browser.close").len(), 1);
        assert!(fake.sent("session.unsubscribe").is_empty());
        assert!(fake.sent("session.end").is_empty());
        assert!(matches!(messages.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)));
    }
}

#[tokio::test(start_paused = true)]
async fn failed_or_timed_out_quit_unsubscribes_and_ends_the_owned_session() {
    use browse_core::BrowserDriver;

    for reply in [Some(Err(command("unknown error", "could not close browser"))), None] {
        let timed_out = reply.is_none();
        let fake = Fake::new(move |method, _| match method {
            "browser.close" => reply.clone(),
            "session.unsubscribe" if timed_out => None,
            _ => Some(Ok(json!({}))),
        });
        let (client, mut messages) = crate::transport::recording_client();
        let driver = crate::BiDiBrowserDriver::start(driver_info(), fake.clone(), Some(client)).await.unwrap();
        let error = driver.quit().await.unwrap_err();
        if timed_out {
            assert!(matches!(error, DriverError::Timeout(d) if d == Duration::from_secs(5)));
        } else {
            assert!(matches!(error, DriverError::Protocol(_)));
        }
        assert_eq!(fake.sent("session.unsubscribe"), [json!({ "subscriptions": ["sub-1"] })]);
        let message = messages.try_recv().expect("session.end before dropping the driver");
        assert_eq!(serde_json::from_str::<Value>(&message).unwrap()["method"], "session.end");
        drop(driver);
        assert!(matches!(messages.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)));
    }
}

#[tokio::test(start_paused = true)]
async fn overloaded_quit_returns_error_and_ends_session_via_close_channel() {
    use browse_core::BrowserDriver;
    use browse_core::ws::OUTBOUND_CAPACITY;

    let (client, mut messages) = crate::transport::recording_client();
    for i in 0..OUTBOUND_CAPACITY {
        client.ws().try_send_text(format!("{{\"id\":{i}}}")).unwrap();
    }
    assert_eq!(client.send("browser.close", json!({})).await, Err(BiDiError::Overloaded));
    let (events, _) = tokio::sync::broadcast::channel(8);
    let pump = tokio::spawn(std::future::pending::<()>()).abort_handle();
    let driver = crate::BiDiBrowserDriver {
        info: driver_info(),
        transport: client.clone(),
        client: Some(client),
        events,
        subscription: std::sync::Mutex::new(None),
        pump,
    };
    let err = driver.quit().await.expect_err("saturated queue must not report successful quit");
    assert!(matches!(err, DriverError::Protocol(_)), "expected Protocol, got {err:?}");
    assert!(messages.close_requested().is_some(), "shutdown must queue close bypassing full queue");
    for i in 0..OUTBOUND_CAPACITY {
        assert_eq!(messages.try_recv().unwrap(), format!("{{\"id\":{i}}}"));
    }
    let end = messages.try_recv().expect("session.end queued via close channel");
    assert_eq!(serde_json::from_str::<Value>(&end).unwrap()["method"], "session.end");
    drop(driver);
    assert!(matches!(messages.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)));
}

#[tokio::test]
async fn open_placed_asks_for_the_requested_window() {
    use browse_core::BrowserDriver;
    let fake = Fake::new(|method, _| match method {
        "browsingContext.create" => Some(Ok(json!({ "context": "new" }))),
        _ => Some(Ok(json!({}))),
    });
    let driver = crate::BiDiBrowserDriver::new(driver_info(), fake.clone()).await.unwrap();
    let opts = TabOptions::default();

    // `open` keeps the browser's default placement.
    driver.open(None, &opts).await.unwrap();
    assert_eq!(fake.sent("browsingContext.create")[0], json!({ "type": "tab", "background": true }));

    driver.open_placed(None, &opts, &WindowPlacement::Default).await.unwrap();
    let created = fake.sent("browsingContext.create");
    assert_eq!(created[1], json!({ "type": "tab", "background": true }));

    driver.open_placed(None, &opts, &WindowPlacement::NewWindow).await.unwrap();
    let created = fake.sent("browsingContext.create");
    assert_eq!(created[2], json!({ "type": "window", "background": true }));

    driver.open_placed(None, &opts, &WindowPlacement::Beside(TargetId::from("reference"))).await.unwrap();
    let created = fake.sent("browsingContext.create");
    assert_eq!(created[3], json!({ "type": "tab", "referenceContext": "reference", "background": true }));

    // keep_visible on NewWindow must not call browsingContext.activate (which raises the new window over the user).
    let visible = TabOptions { keep_visible: true, ..TabOptions::default() };
    driver.open_placed(None, &visible, &WindowPlacement::NewWindow).await.unwrap();
    assert!(fake.sent("browsingContext.activate").is_empty());
}

#[tokio::test]
async fn open_placed_beside_missing_reference_maps_to_stale() {
    use browse_core::{BrowserDriver, DriverError};
    let fake = Fake::new(|method, _| match method {
        "browsingContext.create" => Some(Err(BiDiError::Command { error: "no such frame".into(), message: "gone".into() })),
        _ => Some(Ok(json!({}))),
    });
    let driver = crate::BiDiBrowserDriver::new(driver_info(), fake).await.unwrap();
    let err = driver.open_placed(None, &TabOptions::default(), &WindowPlacement::Beside(TargetId::from("gone"))).await.unwrap_err();
    assert!(matches!(err, DriverError::Stale), "{err:?}");
}

#[tokio::test]
async fn target_windows_reports_and_filters_client_windows() {
    use std::collections::HashMap;
    use browse_core::BrowserDriver;
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    fake.set_tree(json!([
        { "context": "tab-a", "url": "about:blank", "clientWindow": "win-1" },
        { "context": "tab-b", "url": "about:blank", "clientWindow": "win-2" },
        // A top-level entry Firefox didn't give a client window is skipped.
        { "context": "nowin", "url": "about:blank" },
    ]));
    let driver = crate::BiDiBrowserDriver::new(driver_info(), fake.clone()).await.unwrap();

    let all = driver.target_windows(&[]).await.unwrap();
    let expected: HashMap<TargetId, String> = [
        (TargetId::from("tab-a"), "win-1".to_string()),
        (TargetId::from("tab-b"), "win-2".to_string()),
    ]
    .into_iter()
    .collect();
    assert_eq!(all, expected);
    assert_eq!(fake.sent("browsingContext.getTree")[0]["maxDepth"], 0);

    let filtered = driver.target_windows(&[TargetId::from("tab-b")]).await.unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered.get(&TargetId::from("tab-b")).map(String::as_str), Some("win-2"));
    assert!(!filtered.contains_key(&TargetId::from("tab-a")));
}

fn driver_info() -> browse_core::DriverInfo {
    browse_core::DriverInfo {
        id: "bidi+ws".into(),
        name: "WebDriver BiDi".into(),
        protocol: "webdriver-bidi".into(),
        transport: "ws".into(),
        browser: "firefox".into(),
    }
}

#[tokio::test]
async fn watchdog_ignores_transient_about_blank_during_non_blank_navigation() {
    let fake = Fake::new(|method, params| {
        if method == "script.evaluate"
            && params["expression"].as_str().is_some_and(|expr| expr.contains("__browseDocument"))
        {
            return Some(Ok(json!({
                "type": "success",
                "result": {
                    "type": "array",
                    "value": [
                        { "type": "string", "value": "about:blank" },
                        { "type": "string", "value": "complete" },
                        { "type": "null" }
                    ]
                }
            })));
        }
        Some(Ok(json!({})))
    });
    let tab = attach(&fake).await;
    let mut events = tab.events();

    fake.emit("browsingContext.navigationStarted", json!({ "context": "top", "navigation": "n-gate", "url": "http://c/gate" }));
    assert!(matches!(next(&mut events).await, PageEvent::NavigationStarted { .. }));

    // Let the bfcache watchdog fire at least once while the document swap transiently reports about:blank.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        !fake.sent("script.evaluate").is_empty(),
        "watchdog should have probed the pending navigation"
    );
    assert!(
        matches!(events.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
        "transient about:blank must not synthesize a commit"
    );

    // The real navigationCommitted must still be honored (not suppressed as synthesized).
    fake.emit("browsingContext.navigationCommitted", json!({ "context": "top", "navigation": "n-gate", "url": "http://c/gate" }));
    assert!(matches!(next(&mut events).await, PageEvent::FrameDetached(f) if f.as_str() == "child"));
    assert!(matches!(next(&mut events).await, PageEvent::Committed { url, .. } if url == "http://c/gate"));
    assert_eq!(tab.frames().await.unwrap()[0].url, "http://c/gate");
}

#[tokio::test]
async fn network_quiet_wakes_when_the_last_request_finishes() {
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab = attach(&fake).await;
    let request = |id: &str, destination: &str| json!({ "context": "child", "request": { "request": id, "destination": destination } });
    fake.emit("network.beforeRequestSent", request("r1", ""));
    fake.emit("network.beforeRequestSent", request("img", "image"));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let started = std::time::Instant::now();
    let waiting = {
        let tab = tab.clone();
        tokio::spawn(async move { tab.network_quiet(Duration::from_millis(60), Duration::from_secs(3), browse_core::NetQuietDisarm::Never).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "a script request in flight holds the tab");
    fake.emit("network.responseCompleted", request("r1", ""));
    let answer = tokio::time::timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap().unwrap();
    assert!(answer.quiet);
    assert_eq!(answer.inflight, 0, "the image doesn't count");
    assert!(answer.since_last >= Duration::from_millis(60));
    // Woken by the finish and answered one window later, not at the 1 s stale mark.
    assert!(started.elapsed() < Duration::from_millis(700), "took {:?}", started.elapsed());
    let now = tab.network_quiet(Duration::from_millis(60), Duration::ZERO, browse_core::NetQuietDisarm::Never).await.unwrap();
    assert!(now.quiet, "an already quiet tab answers at once");
}

#[tokio::test]
async fn network_quiet_gives_up_at_max_and_ends_when_the_tab_closes() {
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab = attach(&fake).await;
    fake.emit("network.beforeRequestSent", json!({ "context": "top", "request": { "request": "r1" } }));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let answer = tab.network_quiet(Duration::from_millis(50), Duration::from_millis(80), browse_core::NetQuietDisarm::Never).await.unwrap();
    assert_eq!((answer.quiet, answer.inflight), (false, 1));
    let waiting = {
        let tab = tab.clone();
        tokio::spawn(async move { tab.network_quiet(Duration::from_millis(50), Duration::from_secs(3), browse_core::NetQuietDisarm::Never).await })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    fake.emit("browsingContext.contextDestroyed", json!({ "context": "top" }));
    let result = tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
    assert!(matches!(result, Err(DriverError::Closed(_))), "{result:?}");
}

#[tokio::test]
async fn network_quiet_passes_through_the_policy_guard_even_read_only() {
    struct ReadOnly;
    impl browse_core::TabPolicy for ReadOnly {
        fn is_read_only(&self) -> bool {
            true
        }
    }
    let fake = Fake::new(|_, _| Some(Ok(json!({}))));
    let tab: Arc<dyn TabDriver> = attach(&fake).await;
    let guarded = browse_core::GuardedTabDriver::new(tab, Arc::new(ReadOnly));
    let answer = guarded.network_quiet(Duration::ZERO, Duration::ZERO, browse_core::NetQuietDisarm::Never).await.unwrap();
    assert!(answer.quiet, "reading the network state is not input");
}

#[tokio::test]
async fn frameless_tab_skips_per_key_and_per_move_sandbox_evals() {
    use browse_core::{KeyEvent, Modifiers, PointerEvent};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let viewport_calls = Arc::new(AtomicUsize::new(0));
    let vc = viewport_calls.clone();
    let oob_once = Arc::new(AtomicUsize::new(0));
    let oob = oob_once.clone();

    let fake = Fake::new(move |method, params| match method {
        "script.callFunction" if params["functionDeclaration"].as_str().unwrap_or("").contains("focusWatch") => {
            Some(Ok(json!({ "type": "success", "result": { "type": "undefined" } })))
        }
        "script.callFunction" => {
            let call = vc.fetch_add(1, Ordering::SeqCst);
            let (w, h) = if call == 0 { (1280, 800) } else { (800, 600) };
            Some(Ok(json!({
                "type": "success",
                "result": {
                    "type": "array",
                    "value": [
                        { "type": "number", "value": w },
                        { "type": "number", "value": h }
                    ]
                }
            })))
        }
        "input.performActions" => {
            let x = params["actions"][0]["actions"][0]["x"].as_f64().unwrap_or(0.0);
            if x > 900.0 && oob.fetch_add(1, Ordering::SeqCst) == 0 {
                return Some(Err(command("move target out of bounds", "outside resized viewport")));
            }
            Some(Ok(json!({})))
        }
        _ => Some(Ok(json!({}))),
    });
    fake.set_tree(json!([{ "context": "top", "url": "http://a/", "parent": null, "children": [] }]));
    let tab = attach(&fake).await;

    // Keystrokes on a frameless page emit no per-key script.callFunction evals: only the document's one-time focus
    // watch.
    let key_down = KeyEvent { down: true, key: "a".into(), code: "KeyA".into(), text: "a".into(), modifiers: Modifiers::NONE, mac: false };
    let key_up = KeyEvent { down: false, ..key_down.clone() };
    for _ in 0..3 {
        tab.key(key_down.clone()).await.unwrap();
        tab.key(key_up.clone()).await.unwrap();
    }
    let calls = fake.sent("script.callFunction");
    assert_eq!(calls.len(), 1, "frameless key input must not invoke FOCUSED");
    assert!(calls[0]["functionDeclaration"].as_str().unwrap_or("").contains("focusWatch"));

    // 10 consecutive mouse moves must invoke at most 1 lightweight viewport-size read and 0 elementFromPoint/getComputedStyle calls.
    for i in 1..=10 {
        tab.pointer(PointerEvent::Move { x: (i * 20) as f64, y: (i * 15) as f64, modifiers: Modifiers::NONE })
            .await
            .unwrap();
    }
    let calls = fake.sent("script.callFunction");
    assert_eq!(calls.len(), 2, "expected 1 cached viewport read across 10 moves, got {}", calls.len() - 1);
    let decl = calls[1]["functionDeclaration"].as_str().unwrap_or("");
    assert!(!decl.contains("elementFromPoint") && !decl.contains("getComputedStyle"), "unexpected HIT_TEST on frameless page: {decl}");

    // An out-of-bounds error after window shrink triggers a 1-time viewport refresh and retries clamped.
    tab.pointer(PointerEvent::Move { x: 1100.0, y: 750.0, modifiers: Modifiers::NONE }).await.unwrap();
    assert_eq!(fake.sent("script.callFunction").len(), 3, "OOB should refresh cached viewport once");
    let last_action = fake.sent("input.performActions").last().unwrap().clone();
    assert_eq!(last_action["actions"][0]["actions"][0]["x"], 799.0);
    assert_eq!(last_action["actions"][0]["actions"][0]["y"], 599.0);
}

#[tokio::test]
async fn frameless_tab_rereads_a_grown_viewport_instead_of_clamping() {
    use browse_core::{Modifiers, PointerEvent};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let fake = Fake::new(move |method, _| match method {
        "script.callFunction" => {
            let (w, h) = if counter.fetch_add(1, Ordering::SeqCst) == 0 { (500, 400) } else { (1000, 759) };
            Some(Ok(json!({
                "type": "success",
                "result": { "type": "array", "value": [{ "type": "number", "value": w }, { "type": "number", "value": h }] }
            })))
        }
        _ => Some(Ok(json!({}))),
    });
    fake.set_tree(json!([{ "context": "top", "url": "http://a/", "parent": null, "children": [] }]));
    let tab = attach(&fake).await;

    tab.pointer(PointerEvent::Move { x: 40.0, y: 30.0, modifiers: Modifiers::NONE }).await.unwrap();
    assert_eq!(fake.sent("script.callFunction").len(), 1);
    // The window grew to 1000x759: a point past the old 500x400 reads the size again and lands where it was aimed.
    tab.pointer(PointerEvent::Move { x: 959.0, y: 728.0, modifiers: Modifiers::NONE }).await.unwrap();
    assert_eq!(fake.sent("script.callFunction").len(), 2, "a point past the cached size rereads it");
    let last = fake.sent("input.performActions").last().unwrap().clone();
    assert_eq!(last["actions"][0]["actions"][0]["x"], 959.0);
    assert_eq!(last["actions"][0]["actions"][0]["y"], 728.0);
    // Points inside the new size use the cache again.
    tab.pointer(PointerEvent::Move { x: 900.0, y: 700.0, modifiers: Modifiers::NONE }).await.unwrap();
    assert_eq!(fake.sent("script.callFunction").len(), 2);
}

#[tokio::test]
async fn tab_with_child_iframe_still_runs_focused_and_hit_test() {
    use browse_core::{KeyEvent, Modifiers, PointerEvent};

    let fake = Fake::new(|method, _| match method {
        "script.callFunction" => Some(Ok(json!({
            "type": "success",
            "result": { "type": "array", "value": [{ "type": "number", "value": 1000 }, { "type": "number", "value": 700 }] }
        }))),
        _ => Some(Ok(json!({}))),
    });
    fake.set_tree(json!([{ "context": "top", "url": "http://a/", "parent": null, "children": [] }]));
    let tab = attach(&fake).await;
    let mut events = tab.events();

    fake.emit("browsingContext.contextCreated", json!({ "context": "child", "parent": "top", "url": "http://b/" }));
    assert!(matches!(next(&mut events).await, PageEvent::FrameAttached(f) if f.id.as_str() == "child"));

    let key_down = KeyEvent { down: true, key: "x".into(), code: "KeyX".into(), text: "x".into(), modifiers: Modifiers::NONE, mac: false };
    tab.key(key_down).await.unwrap();
    tab.pointer(PointerEvent::Move { x: 50.0, y: 60.0, modifiers: Modifiers::NONE }).await.unwrap();

    let decls: Vec<String> = fake
        .sent("script.callFunction")
        .into_iter()
        .map(|p| p["functionDeclaration"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(decls.iter().any(|d| d.contains("activeElement")), "expected FOCUSED eval when child frame present: {decls:?}");
    assert!(decls.iter().any(|d| d.contains("elementFromPoint")), "expected HIT_TEST eval when child frame present: {decls:?}");
}

#[tokio::test]
async fn going_back_to_the_url_without_its_fragment_reports_the_new_url() {
    // Firefox sends no event for `/#x` back to `/`; the driver reads the URL itself.
    let fake = Fake::new(|method, _| match method {
        "script.callFunction" => Some(Ok(json!({ "type": "success", "result": { "type": "string", "value": "http://a/" } }))),
        _ => Some(Ok(json!({}))),
    });
    fake.set_tree(json!([{ "context": "top", "url": "http://a/#x", "parent": null, "children": [] }]));
    let tab = attach(&fake).await;
    let mut events = tab.events();
    assert!(tab.traverse_history(-1).await.unwrap());
    assert_eq!(tab.frames().await.unwrap()[0].url, "http://a/");
    loop {
        if let PageEvent::UrlChanged { frame, url } = next(&mut events).await {
            assert_eq!((frame.as_str(), url.as_str()), ("top", "http://a/"));
            break;
        }
    }
}

#[tokio::test]
async fn a_history_step_to_another_document_is_left_to_its_events() {
    // The old document still answers while the new one loads: only a fragment-only change is taken from it.
    let fake = Fake::new(|method, _| match method {
        "script.callFunction" => Some(Ok(json!({ "type": "success", "result": { "type": "string", "value": "http://c/" } }))),
        _ => Some(Ok(json!({}))),
    });
    fake.set_tree(json!([{ "context": "top", "url": "http://a/#x", "parent": null, "children": [] }]));
    let tab = attach(&fake).await;
    assert!(tab.traverse_history(-1).await.unwrap());
    assert_eq!(tab.frames().await.unwrap()[0].url, "http://a/#x");
}

#[tokio::test]
async fn cancelling_release_drops_buffered_press_and_clamps_flushed_release() {
    use browse_core::{Modifiers, MouseButton, PointerEvent};

    let fake = Fake::new(|method, _| match method {
        "script.callFunction" => Some(Ok(json!({
            "type": "success",
            "result": { "type": "array", "value": [{ "type": "number", "value": 800 }, { "type": "number", "value": 600 }] }
        }))),
        _ => Some(Ok(json!({}))),
    });
    fake.set_tree(json!([{ "context": "top", "url": "http://a/", "parent": null, "children": [] }]));
    let tab = attach(&fake).await;

    // A press still held back in the driver is dropped instead of sent as a click.
    tab.pointer(PointerEvent::Down { x: 100.0, y: 120.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE })
        .await
        .unwrap();
    tab.pointer(PointerEvent::Up { x: -1.0, y: -1.0, button: MouseButton::Left, click_count: 0, modifiers: Modifiers::NONE })
        .await
        .unwrap();
    assert!(fake.sent("input.performActions").is_empty());

    // Once flushed, an off-viewport release is clamped into the viewport so Firefox never rejects it as out of bounds.
    tab.pointer(PointerEvent::Down { x: 100.0, y: 120.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE })
        .await
        .unwrap();
    tab.pointer(PointerEvent::Move { x: 140.0, y: 160.0, modifiers: Modifiers::NONE }).await.unwrap();
    tab.pointer(PointerEvent::Up { x: -1.0, y: -1.0, button: MouseButton::Left, click_count: 0, modifiers: Modifiers::NONE })
        .await
        .unwrap();
    let performed = fake.sent("input.performActions");
    let last_actions = &performed.last().unwrap()["actions"][0]["actions"];
    assert_eq!(last_actions[0]["type"], "pointerMove");
    assert_eq!((&last_actions[0]["x"], &last_actions[0]["y"]), (&json!(0.0), &json!(0.0)));
    assert_eq!(last_actions[1], json!({ "type": "pointerUp", "button": 0 }));
}

#[tokio::test]
async fn flushed_release_keeps_held_and_position_on_error_but_clears_on_stale() {
    use browse_core::{Modifiers, MouseButton, PointerEvent};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 0 = succeed, 1 = transient failure, 2 = detached child frame (no such frame -> Stale).
    let up_mode = Arc::new(AtomicUsize::new(0));
    let mode = up_mode.clone();
    let fake = Fake::new(move |method, params| match method {
        "script.callFunction"
            if params["target"]["context"] == "top"
                && params["functionDeclaration"].as_str().unwrap_or("").contains("elementFromPoint") =>
        {
            let x = params["arguments"][0]["value"].as_f64().unwrap_or(0.0);
            let value = if x >= 100.0 {
                json!([
                    { "type": "number", "value": 800 },
                    { "type": "number", "value": 600 },
                    { "type": "window", "value": { "context": "child" } },
                    { "type": "number", "value": 100 },
                    { "type": "number", "value": 50 }
                ])
            } else {
                json!([{ "type": "number", "value": 800 }, { "type": "number", "value": 600 }])
            };
            Some(Ok(json!({ "type": "success", "result": { "type": "array", "value": value } })))
        }
        "script.callFunction" => Some(Ok(json!({
            "type": "success",
            "result": { "type": "array", "value": [{ "type": "number", "value": 400 }, { "type": "number", "value": 300 }] }
        }))),
        "input.performActions" => {
            let is_up = params["actions"][0]["actions"]
                .as_array()
                .is_some_and(|actions| actions.iter().any(|step| step["type"] == "pointerUp"));
            if is_up {
                match mode.swap(0, Ordering::SeqCst) {
                    1 => return Some(Err(command("unknown error", "transient failure"))),
                    2 => return Some(Err(command("no such frame", "Browsing Context with id child not found"))),
                    _ => {}
                }
            }
            Some(Ok(json!({})))
        }
        _ => Some(Ok(json!({}))),
    });
    let tab = attach(&fake).await;
    let down = PointerEvent::Down { x: 150.0, y: 120.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE };
    let drag_move = PointerEvent::Move { x: 180.0, y: 150.0, modifiers: Modifiers::NONE };
    let cancel_up = PointerEvent::Up { x: -1.0, y: -1.0, button: MouseButton::Left, click_count: 0, modifiers: Modifiers::NONE };

    // A transient failure retains both the held iframe route and the prior cached pointer position.
    tab.pointer(down).await.unwrap();
    tab.pointer(drag_move).await.unwrap();
    up_mode.store(1, Ordering::SeqCst);
    let err = tab.pointer(cancel_up).await.unwrap_err();
    assert!(!matches!(err, DriverError::Stale), "{err:?}");

    tab.pointer(cancel_up).await.unwrap();
    let performed = fake.sent("input.performActions");
    let retry = performed.last().unwrap();
    assert_eq!(retry["context"], "child");
    let retry_actions = &retry["actions"][0]["actions"];
    assert_eq!(retry_actions[0]["type"], "pointerMove");
    assert_eq!((&retry_actions[0]["x"], &retry_actions[0]["y"]), (&json!(0.0), &json!(0.0)));
    assert_eq!(retry_actions[1], json!({ "type": "pointerUp", "button": 0 }));

    // A Stale failure (detached iframe) clears the held route so later input can target the top frame again.
    tab.pointer(down).await.unwrap();
    tab.pointer(drag_move).await.unwrap();
    up_mode.store(2, Ordering::SeqCst);
    let err = tab.pointer(cancel_up).await.unwrap_err();
    assert!(matches!(err, DriverError::Stale), "{err:?}");

    tab.pointer(PointerEvent::Move { x: 20.0, y: 30.0, modifiers: Modifiers::NONE }).await.unwrap();
    assert_eq!(fake.sent("input.performActions").last().unwrap()["context"], "top");
}
