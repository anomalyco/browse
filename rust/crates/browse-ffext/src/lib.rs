//! Authenticated WebExtension implementation of `browse_core::{BrowserDriver, TabDriver, CaptureDriver}`.
//!
//! Uses zero `--remote-debugging-port` and zero `debugger` API. Speaks JSON RPC over an already-authenticated
//! WebSocket established by `browse-relay`'s pairing handshake (`/firefox-extension`).

mod capture;
mod eval;
mod input;
mod quiet;
mod tab;
mod transport;

#[cfg(test)]
mod input_tests;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use browse_core::{
    BrowserDriver, BrowserEvent, DriverError, DriverInfo, DriverResult, TabDriver, TabOptions, TargetId,
    WindowPlacement,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

pub use tab::FfExtTabDriver;
pub use transport::{ExtEvent, FfExtTransport, HelloInfo, RpcError};

pub type EventLogger = fn(&str, &[(&str, Value)]);

static EVENT_LOGGER: std::sync::OnceLock<EventLogger> = std::sync::OnceLock::new();

/// Installs the host logger for top-frame WebExtension navigation diagnostics.
pub fn set_event_logger(logger: EventLogger) {
    let _ = EVENT_LOGGER.set(logger);
}

pub(crate) fn log_event(event: &str, fields: &[(&str, Value)]) {
    if let Some(logger) = EVENT_LOGGER.get() {
        logger(event, fields);
    }
}

/// Unsupported payload when the extension advertises a different helper bundle version.
pub(crate) const HELPER_BUNDLE_UNSUPPORTED: &str =
    "the helper bundle version of this Firefox add-on (update or reload the add-on)";

/// Expected packaged helper bundle version advertised by the Firefox extension.
pub const EXPECTED_HELPERS_VERSION: &str = browse_core::protocol_gen::CAPABILITY_FFEXT_HELPERS;

pub struct FfExtBrowserDriver {
    info: DriverInfo,
    version: Option<String>,
    transport: Arc<FfExtTransport>,
    events: Arc<Mutex<Option<broadcast::Sender<BrowserEvent>>>>,
    pump: tokio::task::AbortHandle,
}

impl FfExtBrowserDriver {
    /// Builds a `BrowserDriver` over an authenticated Firefox WebExtension transport.
    pub fn from_transport(transport: Arc<FfExtTransport>, hello: HelloInfo) -> Arc<Self> {
        let browser = format!("{} {}", hello.browser, hello.version).trim().to_string();
        let version = (!hello.version.is_empty()).then_some(hello.version);
        let info = DriverInfo {
            id: "ffext+ws".into(),
            name: format!("{} WebExtension", hello.browser),
            protocol: "firefox-webext".into(),
            transport: "ws".into(),
            browser,
        };
        let (tx, _) = broadcast::channel(256);
        let events = Arc::new(Mutex::new(Some(tx)));
        let pump_events = events.clone();
        let mut raw = transport.control_events();
        let lag_transport = transport.clone();
        let pump = tokio::spawn(async move {
            fn emit(events: &Mutex<Option<broadcast::Sender<BrowserEvent>>>, event: BrowserEvent) {
                if let Some(sender) = events.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                    let _ = sender.send(event);
                }
            }
            if !lag_transport.is_closed() {
                let mut last_seq: Option<u64> = None;
                loop {
                    match raw.recv().await {
                        Ok(ev) => {
                            if let Some(prev) = last_seq
                                && ev.seq != prev.saturating_add(1)
                            {
                                // Fail closed on sequence gap so stale browser/tab state cannot persist.
                                lag_transport.close(1011, "control event sequence gap");
                                break;
                            }
                            last_seq = Some(ev.seq);
                            match ev.event.as_str() {
                                "tab.created" => {
                                    if let Some(tab_id) = ev.params.get("tabId").and_then(Value::as_i64) {
                                        let opener = ev
                                            .params
                                            .get("openerTabId")
                                            .and_then(Value::as_i64)
                                            .map(|id| TargetId::from(id.to_string()));
                                        let url = ev
                                            .params
                                            .get("url")
                                            .and_then(Value::as_str)
                                            .unwrap_or("about:blank")
                                            .to_string();
                                        let lent = ev.params.get("lent").and_then(Value::as_bool).unwrap_or(false);
                                        emit(
                                            &pump_events,
                                            BrowserEvent::TabOpened {
                                                target: TargetId::from(tab_id.to_string()),
                                                opener,
                                                url,
                                                lent,
                                            },
                                        );
                                    }
                                }
                                "tab.removed" => {
                                    if let Some(tab_id) = ev.params.get("tabId").and_then(Value::as_i64) {
                                        emit(
                                            &pump_events,
                                            BrowserEvent::TabClosed {
                                                target: TargetId::from(tab_id.to_string()),
                                            },
                                        );
                                    }
                                }
                                "transport.closed" => break,
                                _ => {}
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // Fail closed when upstream control events are lost.
                            lag_transport.close(1011, "control event stream lagged");
                            break;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
            let sender = pump_events.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(sender) = sender {
                let _ = sender.send(BrowserEvent::Disconnected);
            }
        });

        Arc::new(Self { info, version, transport, events, pump: pump.abort_handle() })
    }

    pub fn transport(&self) -> &Arc<FfExtTransport> {
        &self.transport
    }

    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

impl Drop for FfExtBrowserDriver {
    fn drop(&mut self) {
        self.pump.abort();
        self.transport.shutdown();
    }
}

#[async_trait]
impl BrowserDriver for FfExtBrowserDriver {
    fn info(&self) -> &DriverInfo {
        &self.info
    }

    fn events(&self) -> broadcast::Receiver<BrowserEvent> {
        match self.events.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            Some(sender) => sender.subscribe(),
            None => broadcast::channel(1).1,
        }
    }

    async fn open(&self, url: Option<&str>, opts: &TabOptions) -> DriverResult<TargetId> {
        self.open_placed(url, opts, &WindowPlacement::Default).await
    }

    async fn open_placed(
        &self,
        url: Option<&str>,
        opts: &TabOptions,
        placement: &WindowPlacement,
    ) -> DriverResult<TargetId> {
        let mut params = json!({
            "url": url.unwrap_or("about:blank"),
            "active": opts.keep_visible,
        });
        match placement {
            WindowPlacement::Default => {}
            WindowPlacement::NewWindow => {
                params["newWindow"] = json!(true);
            }
            WindowPlacement::Beside(ref_target) => {
                let beside_id = ref_target.as_str().parse::<i64>().map_err(|_| DriverError::Stale)?;
                params["besideTabId"] = json!(beside_id);
            }
        }
        let res = self.transport.send("tabs.create", params).await.map_err(RpcError::into_driver_error)?;
        let tab_id = res
            .get("tabId")
            .and_then(Value::as_i64)
            .ok_or_else(|| DriverError::Protocol("tabs.create returned no tabId".into()))?;
        Ok(TargetId::from(tab_id.to_string()))
    }

    async fn target_windows(&self, targets: &[TargetId]) -> DriverResult<HashMap<TargetId, String>> {
        let tab_ids: Vec<i64> = targets.iter().filter_map(|t| t.as_str().parse::<i64>().ok()).collect();
        let res = self
            .transport
            .send("tabs.windows", json!({ "tabIds": tab_ids }))
            .await
            .map_err(RpcError::into_driver_error)?;
        let mut map = HashMap::new();
        if let Some(obj) = res.as_object() {
            for (k, v) in obj {
                if let Some(w) = v.as_str() {
                    map.insert(TargetId::from(k.as_str()), w.to_string());
                }
            }
        }
        Ok(map)
    }

    async fn close(&self, target: &TargetId) -> DriverResult<()> {
        let tab_id = target.as_str().parse::<i64>().map_err(|_| DriverError::Stale)?;
        self.transport
            .send("tabs.close", json!({ "tabId": tab_id }))
            .await
            .map_err(RpcError::into_driver_error)?;
        Ok(())
    }

    async fn release(&self, target: &TargetId) -> DriverResult<()> {
        let tab_id = target.as_str().parse::<i64>().map_err(|_| DriverError::Stale)?;
        self.transport
            .send("tabs.release", json!({ "tabId": tab_id }))
            .await
            .map_err(RpcError::into_driver_error)?;
        Ok(())
    }

    async fn attach(&self, target: &TargetId) -> DriverResult<Arc<dyn TabDriver>> {
        let tab_id = target.as_str().parse::<i64>().map_err(|_| DriverError::Stale)?;
        let tab = FfExtTabDriver::attach(self.transport.clone(), tab_id).await?;
        Ok(tab)
    }

    async fn shutdown(&self) {
        self.transport.shutdown_and_wait().await;
    }
}