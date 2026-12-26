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

/// Runs `work` on `page`, failing with the dialog's message as soon as one opens instead of waiting on a paused page.
pub(crate) async fn while_unpaused<T>(page: &TabPage, work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    page.ensure_no_dialog().await?;
    tokio::select! {
        result = work => result,
        _ = page.dialog_opened() => Err(page.ensure_no_dialog().await.err().unwrap_or_else(|| anyhow::anyhow!("The page opened a dialog; answer it with the dialog tool and try again."))),
    }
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
}
