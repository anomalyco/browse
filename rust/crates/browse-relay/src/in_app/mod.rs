//! The in-app browser: a desktop host connects over `GET /in-app` and offers one private pane per open session scope.
//! One host at a time; a newer one that proves it is alive replaces the older.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use browse_core::ws::{WRITE_TIMEOUT, WsActor, WsEvent, WsEvents, WsHandle};
use hyper::StatusCode;
use hyper::header::HeaderMap;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;

mod cdp;
mod driver;
#[cfg(test)]
mod edge_tests;
#[cfg(test)]
mod isolation_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod testing;
mod transport;
mod wire;
#[cfg(test)]
mod wire_tests;

use driver::InAppPane;
use transport::Transport;
use wire::{Features, Hello, HelloError, SessionSync};

use crate::protocol::{CLOSE_HELLO_OR_LIVENESS, CLOSE_INCOMPATIBLE, CLOSE_REPLACED};
use crate::relay::{Caller, PaneChanges, PaneHost, Relay, State};
use crate::rlog;

pub(crate) const ROUTE: &str = "/in-app";
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
static NEXT_REG_ID: AtomicU64 = AtomicU64::new(1);

/// Why an authenticated request may not open this connection.
pub(crate) fn refusal(method: &hyper::Method, headers: &HeaderMap) -> Option<(StatusCode, &'static str)> {
    if method != hyper::Method::GET {
        return Some((StatusCode::METHOD_NOT_ALLOWED, "Use GET"));
    }
    // By presence: a web page never talks to this route, whatever its Origin says.
    headers.contains_key(hyper::header::ORIGIN).then_some((StatusCode::FORBIDDEN, "Requests from web pages can't open the in-app connection"))
}

/// Who a request comes from: an OpenCode session only when the client says it is OpenCode.
pub(crate) fn caller(client: Option<&str>, session: Option<&str>) -> Caller {
    session
        .filter(|_| client.is_some_and(crate::surface::is_opencode))
        .and_then(|id| browse_core::SessionId::parse(id).ok())
        .map_or(Caller::Shared, Caller::OpenCode)
}

pub(crate) struct InAppHost {
    reg_id: u64,
    transport: Arc<Transport>,
}

/// Why a candidate connection was turned away.
enum Turned {
    Unanswered(&'static str),
    Incompatible(String),
    RelayStopping,
}

impl Turned {
    fn frame(&self) -> (u16, &str) {
        match self {
            Self::Unanswered(why) => (CLOSE_HELLO_OR_LIVENESS, why),
            Self::Incompatible(why) => (CLOSE_INCOMPATIBLE, why),
            Self::RelayStopping => (1001, "relay closed"),
        }
    }
}

enum Registration {
    Accept,
    Replace,
}

/// Serves one upgraded connection until it ends.
pub(crate) async fn run<S>(relay: Arc<Relay>, ws: WebSocketStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (handle, mut events) = WsActor::spawn(ws, WRITE_TIMEOUT);
    let hello = match read_hello(&mut events).await {
        Ok(hello) => hello,
        Err(turned) => return turn_away(&handle, &turned),
    };
    let host = Arc::new(InAppHost { reg_id: NEXT_REG_ID.fetch_add(1, Ordering::Relaxed), transport: Transport::new(handle, hello.sync) });
    let joining = Joining { relay: relay.clone(), host: host.clone(), features: hello.features };
    let reader = tokio::spawn(joining.clone().read(events));
    let registered = {
        let _one_at_a_time = relay.in_app_lock.lock().await;
        joining.register(hello.version).await
    };
    match registered {
        Ok(Registration::Accept) => rlog!("in_app.connected"),
        Ok(Registration::Replace) => rlog!("in_app.replaced"),
        Err(turned) => {
            let (code, why) = turned.frame();
            rlog!("in_app.rejected", code = code, reason = why);
            host.transport.close(code, why);
        }
    }
    let _ = reader.await;
}

/// Ends the connection when the relay shuts down, after its tabs closed.
pub(crate) async fn shutdown(relay: &Relay, limit: Duration) {
    let host = relay.st().pane_registry.in_app.take();
    if let Some(host) = host {
        host.transport.shutdown(limit).await;
    }
}

fn turn_away(handle: &WsHandle, turned: &Turned) {
    let (code, why) = turned.frame();
    rlog!("in_app.rejected", code = code, reason = why);
    handle.close(Some(WsHandle::close_frame(code, why)));
}

async fn read_hello(events: &mut WsEvents) -> Result<Hello, Turned> {
    let first = async {
        loop {
            match events.recv().await {
                Some(WsEvent::Pong) => {}
                Some(WsEvent::Text(text)) => return Some(text),
                Some(WsEvent::Closed(_)) | None => return None,
            }
        }
    };
    let text = match tokio::time::timeout(HELLO_TIMEOUT, first).await {
        Err(_) => return Err(Turned::Unanswered("no hello within 10 s")),
        Ok(None) => return Err(Turned::Unanswered("closed before hello")),
        Ok(Some(text)) => text,
    };
    Hello::decode(&text).map_err(|error| match error {
        HelloError::NotHello => Turned::Unanswered("expected hello"),
        // A close reason holds at most 123 bytes.
        HelloError::Incompatible(mut why) => {
            let end = (0..=why.len().min(120)).rev().find(|at| why.is_char_boundary(*at)).unwrap_or(0);
            why.truncate(end);
            Turned::Incompatible(why)
        }
    })
}

#[derive(Clone)]
struct Joining {
    relay: Arc<Relay>,
    host: Arc<InAppHost>,
    features: Features,
}

impl Joining {
    async fn read(self, events: WsEvents) {
        self.host.transport.read(events, |sync| self.relay.change_panes(|st| self.sync(st, &sync))).await;
        let changes = self.leave();
        self.relay.apply_pane_changes(changes);
    }

    async fn register(&self, version: Option<String>) -> Result<Registration, Turned> {
        let (relay, host) = (&self.relay, &self.host);
        if !host.transport.probe(PROBE_TIMEOUT).await {
            return Err(Turned::Unanswered("no answer to ping"));
        }
        let (old, changes) = {
            let mut st = relay.st();
            if relay.is_stopping() {
                return Err(Turned::RelayStopping);
            }
            let sync = host.transport.go_live(wire::ready(&relay.version)).ok_or(Turned::Unanswered("closed during handshake"))?;
            let old = st.pane_registry.in_app.replace(host.clone());
            let mut changes = st.install_pane_host(&relay.instance_id, PaneHost { reg_id: host.reg_id, prefer_in_app: sync.prefer_in_app, version });
            changes.merge(self.sync(&mut st, &sync));
            (old, changes)
        };
        let registration = match old {
            Some(old) => {
                old.transport.close(CLOSE_REPLACED, "another in-app browser took over");
                Registration::Replace
            }
            None => Registration::Accept,
        };
        relay.apply_pane_changes(changes);
        Ok(registration)
    }

    /// Applies a full snapshot of the host's sessions. Does nothing once another host replaced this one.
    fn sync(&self, st: &mut State, sync: &SessionSync) -> PaneChanges {
        let (relay, transport) = (&self.relay, &self.host.transport);
        let changes = st.sync_panes(&relay.instance_id, relay.port, self.host.reg_id, sync.prefer_in_app, &sync.sessions, |pane, _| {
            Arc::new(InAppPane::new(pane, transport.clone(), Arc::downgrade(relay), self.features))
        });
        for pane in st.panes.values().filter(|pane| pane.host_reg_id == self.host.reg_id) {
            driver::set_fallback(transport, pane.id, pane.members.iter().find(|m| m.as_str() == pane.scope.as_str()).or(pane.members.first()).cloned());
        }
        changes
    }

    fn leave(&self) -> PaneChanges {
        let mut st = self.relay.st();
        if st.pane_registry.in_app.as_ref().is_some_and(|now| Arc::ptr_eq(now, &self.host)) {
            st.pane_registry.in_app = None;
        }
        st.drop_pane_host(&self.relay.instance_id, self.host.reg_id)
    }
}
