//! Small page helpers over `browse_core::TabDriver`.

use std::future::Future;
use std::sync::Arc;

use browse_core::{CallOptions, Evaluated, Realm, Returns, TabDriver, TabId, ToolContext, Viewport as DriverViewport, World};
use browse_page::TabPage;
use serde_json::Value;

use crate::bail_user;

pub(crate) type Viewport = DriverViewport;

pub(crate) async fn viewport(driver: &dyn TabDriver) -> anyhow::Result<Viewport> {
    Ok(driver.viewport().await?)
}

/// Evaluates `expression` in the driver's isolated world of the tab's main frame and returns its JSON value.
pub(crate) async fn evaluate(driver: &dyn TabDriver, expression: &str) -> anyhow::Result<Value> {
    let frames = driver.frames().await?;
    let main = frames
        .first()
        .ok_or_else(|| anyhow::anyhow!("the page has no main frame"))?
        .id
        .clone();
    let realm = Realm { frame: main, world: World::Isolated };
    let opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };
    match driver.evaluate(&realm, expression, opts).await? {
        Ok(Evaluated::Json(value)) => Ok(value),
        Ok(_) => Ok(Value::Null),
        Err(err) => bail_user!("{}", err.message),
    }
}

/// The tab's page, failing at once with the dialog's message while an alert, confirm or prompt is open: a paused page
/// doesn't answer screenshots or capture setup, which would otherwise wait for the driver's timeout.
pub(crate) async fn unpaused(ctx: &ToolContext, tab: TabId) -> anyhow::Result<(Arc<TabPage>, Arc<dyn TabDriver>)> {
    let page = browse_page::state::tab(ctx, tab).await?.page(ctx).await?;
    page.ensure_no_dialog().await?;
    let driver = page.driver().clone();
    Ok((page, driver))
}

/// Runs `work` on `page`, failing with the dialog's message as soon as one pauses it instead of waiting on a paused page.
pub(crate) async fn while_unpaused<T>(page: &TabPage, work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    page.guard_dialog(async { Ok(work.await) }).await?
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::testing::{FakeCdp, call, context, settle};

    #[tokio::test]
    async fn captures_fail_at_once_with_the_open_dialogs_message() {
        let cdp = FakeCdp::new();
        cdp.reply("Page.getFrameTree", json!({ "frameTree": { "frame": { "id": "main", "url": "about:blank", "loaderId": "l1" } } }));
        let ctx = context(cdp.clone(), vec![]);
        // Attach the page model, as an earlier click would have, then let the page open an alert.
        browse_page::state::tab(&ctx, 1).await.unwrap().page(&ctx).await.unwrap();
        cdp.emit("Page.javascriptDialogOpening", json!({ "type": "alert", "message": "hi", "url": "about:blank" }), None);
        settle().await;
        let tools: [(&dyn browse_core::Tool, serde_json::Value); 4] = [
            (&crate::screenshot::ScreenshotTool, json!({})),
            (&crate::screenshot::ScreenshotTool, json!({ "fullPage": true })),
            (&crate::console::ConsoleTool, json!({ "action": "start" })),
            (&crate::network::NetworkTool, json!({ "action": "start" })),
        ];
        for (tool, args) in tools {
            let (is_error, output) = call(&ctx, tool, args.clone()).await;
            assert!(is_error, "{args}: {output}");
            assert!(output.as_str().unwrap_or_default().contains("An alert dialog is open: \"hi\""), "{args}: {output}");
        }
        assert!(cdp.calls("Page.captureScreenshot").is_empty());
        assert!(cdp.calls("Runtime.enable").is_empty() && cdp.calls("Network.enable").is_empty());
    }

    struct SlowDialogCdp {
        inner: std::sync::Arc<FakeCdp>,
        delay: Option<std::time::Duration>,
    }

    #[async_trait::async_trait]
    impl browse_cdp::Cdp for SlowDialogCdp {
        async fn send(
            &self,
            method: &str,
            params: serde_json::Value,
            session_id: Option<&str>,
        ) -> Result<serde_json::Value, browse_cdp::CdpError> {
            if method == "Page.handleJavaScriptDialog" {
                match self.delay {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending::<()>().await,
                }
            }
            browse_cdp::Cdp::send(self.inner.as_ref(), method, params, session_id).await
        }

        fn events(&self) -> tokio::sync::broadcast::Receiver<browse_cdp::CdpEvent> {
            browse_cdp::Cdp::events(self.inner.as_ref())
        }
    }

    #[tokio::test]
    async fn while_unpaused_ignores_auto_answered_dialog_and_aborts_on_pausing_dialog() {
        use std::sync::Arc;
        use std::time::Duration;

        use browse_page::page::{DialogPolicy, TabEvent};

        for policy in [Some(DialogPolicy::Accept), Some(DialogPolicy::Dismiss), None] {
            let raw = FakeCdp::new();
            raw.reply("Page.getFrameTree", json!({ "frameTree": { "frame": { "id": "main", "url": "about:blank", "loaderId": "l1" } } }));
            let driver: Arc<dyn browse_core::TabDriver> = browse_cdp::CdpTabDriver::new(Arc::new(SlowDialogCdp {
                inner: raw.clone(),
                delay: Some(Duration::from_millis(50)),
            }));
            let page = browse_page::TabPage::attach(1, driver).await.unwrap();
            page.set_dialog_policy(policy, None);

            let work = async {
                raw.emit("Page.javascriptDialogOpening", json!({ "type": "confirm", "message": "Sure?", "url": "about:blank" }), None);
                while page.events_since(0).iter().all(|e| !matches!(e, TabEvent::Dialog(_))) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                while page.dialog().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(42)
            };

            let result = tokio::time::timeout(Duration::from_secs(5), super::while_unpaused(&page, work))
                .await
                .expect("while_unpaused timed out");
            match policy {
                Some(_) => {
                    assert_eq!(result.unwrap(), 42);
                    assert!(page.events_since(0).iter().any(|e| matches!(e, TabEvent::DialogClosed { auto: true, .. })));
                }
                None => {
                    let err = result.unwrap_err().to_string();
                    assert!(err.contains("A confirm dialog is open: \"Sure?\""), "{err}");
                }
            }
        }
    }

    #[tokio::test]
    async fn while_unpaused_waits_only_one_grace_period_for_stuck_auto_dialog() {
        use std::sync::Arc;
        use std::time::Duration;

        use browse_page::page::DialogPolicy;

        let raw = FakeCdp::new();
        raw.reply("Page.getFrameTree", json!({ "frameTree": { "frame": { "id": "main", "url": "about:blank", "loaderId": "l1" } } }));
        let driver: Arc<dyn browse_core::TabDriver> =
            browse_cdp::CdpTabDriver::new(Arc::new(SlowDialogCdp { inner: raw.clone(), delay: None }));
        let page = browse_page::TabPage::attach(1, driver).await.unwrap();
        page.set_dialog_policy(Some(DialogPolicy::Accept), None);

        let started = tokio::time::Instant::now();
        let work = async {
            raw.emit("Page.javascriptDialogOpening", json!({ "type": "confirm", "message": "Stuck?", "url": "about:blank" }), None);
            std::future::pending::<anyhow::Result<()>>().await
        };
        // One auto-dialog grace period is 2s; waiting a second time would push this past 4s.
        let err = tokio::time::timeout(Duration::from_millis(3_500), super::while_unpaused(&page, work))
            .await
            .expect("while_unpaused waited longer than one auto-dialog grace period")
            .unwrap_err()
            .to_string();
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(1_900), "returned before grace period: {elapsed:?}");
        assert!(err.contains("A confirm dialog is open: \"Stuck?\""), "{err}");
    }
}
