//! The wait before a compact snapshot right after a navigation browse watched. Pages often render their content from
//! requests made after load (search results, app shells), so the snapshot waits until the tab's network and the DOM
//! have both been quiet for 120 ms, captures, then checks that no request was in flight and the DOM didn't change
//! before the capture ran; if either did, it waits and captures again. Each document is settled once: later snapshots
//! of it capture at once, and the final check tells the extension to stop watching the tab's requests. A driver
//! without the network signal, or `BROWSE_SETTLE=legacy`, keeps the earlier wait (`settle_recent_navigation`).

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use browse_core::{DriverError, DriverResult, LoadState, NetQuiet, NetQuietDisarm};

use crate::page::{TabPage, v};
use crate::snapshot::Capture;

/// How long the network and the DOM must both stay quiet.
const QUIET: Duration = Duration::from_millis(120);
/// Wait, capture and verify passes at most.
const ATTEMPTS: u32 = 3;
/// Only a document that committed this recently is waited for.
const RECENT: Duration = Duration::from_secs(5);
/// The wait is at most half the snapshot's time left, and never more than this.
const MAX_BUDGET: Duration = Duration::from_millis(1_000);
/// Room for the answer to travel back after a page-side wait ends.
const SLACK: Duration = Duration::from_millis(200);

/// `BROWSE_SETTLE=legacy` keeps the earlier wait. Read once.
pub(crate) fn legacy_env() -> bool {
    static LEGACY: OnceLock<bool> = OnceLock::new();
    *LEGACY.get_or_init(|| is_legacy(std::env::var("BROWSE_SETTLE").ok().as_deref()))
}

fn is_legacy(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim().eq_ignore_ascii_case("legacy"))
}

/// What the settle needs from the tab (`PageProbe`, or a fake in tests).
pub(crate) trait Probe: Sync {
    /// The main document committed under 5 s ago and no dialog is open.
    fn recent(&self) -> bool;
    /// The main document's generation, which a navigation changes.
    fn document(&self) -> Option<u64>;
    /// The document the settle last finished on; `set_settled` records it.
    fn settled(&self) -> Option<u64>;
    fn set_settled(&self, document: Option<u64>);
    /// `TabDriver::network_quiet`.
    fn network_quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> impl Future<Output = DriverResult<NetQuiet>> + Send;
    /// `helpers.domQuiet`: the DOM epoch once the document was quiet for `quiet` (or at `max`); `None` when the
    /// page didn't answer.
    fn dom_quiet(&self, quiet: Duration, max: Duration) -> impl Future<Output = Option<u64>> + Send;
    /// The earlier wait, unchanged.
    fn legacy(&self, deadline: Instant) -> impl Future<Output = ()> + Send;
}

/// Settles the page if it just navigated, then captures. `capture(first)` runs the capture; `first` is true only on
/// the first pass, which alone may take capture's own short wait for pages that look unfinished (`needsSettle`).
pub(crate) async fn settled<P, C, F>(probe: &P, legacy: bool, deadline: Instant, mut capture: C) -> Result<Capture>
where
    P: Probe,
    C: FnMut(bool) -> F,
    F: Future<Output = Result<Capture>>,
{
    if legacy {
        probe.legacy(deadline).await;
        return capture(true).await;
    }
    if !probe.recent() || probe.settled().is_some_and(|done| probe.document() == Some(done)) {
        return capture(true).await;
    }
    let left = deadline.saturating_duration_since(Instant::now());
    let budget_end = Instant::now() + (left / 2).min(MAX_BUDGET);
    let mut last = None;
    for attempt in 1..=ATTEMPTS {
        let remaining = budget_end.saturating_duration_since(Instant::now());
        let document = probe.document();
        let network = async { probe.network_quiet(QUIET, remaining, NetQuietDisarm::Never).await.map(|_| ()) };
        let dom = async { Ok::<_, DriverError>(probe.dom_quiet(QUIET, remaining).await) };
        let dom = match tokio::try_join!(network, dom) {
            Ok(((), dom)) => dom,
            // The driver can't tell (Unsupported: an older extension, a document past its watch window): the
            // earlier wait, or the capture already taken.
            Err(_) => {
                if let Some(capture) = last {
                    probe.set_settled(document);
                    return Ok(capture);
                }
                probe.legacy(deadline).await;
                return capture(true).await;
            }
        };
        let captured = capture(attempt == 1).await?;
        if attempt == ATTEMPTS || Instant::now() >= budget_end {
            if probe.document() == document {
                let _ = probe.network_quiet(Duration::ZERO, Duration::ZERO, NetQuietDisarm::Always).await;
            }
            probe.set_settled(document);
            return Ok(captured);
        }
        let unchanged = match (dom, captured.epoch) {
            (Some(quiet), Some(captured)) => quiet == captured,
            _ => true,
        } && probe.document() == document;
        // Unless a request is still in flight this is the last check, so the extension can stop watching the tab.
        let disarm = if unchanged { NetQuietDisarm::IfIdle } else { NetQuietDisarm::Never };
        let idle = match probe.network_quiet(Duration::ZERO, Duration::ZERO, disarm).await {
            Ok(status) => status.inflight == 0,
            Err(_) => true,
        };
        if idle && unchanged && probe.document() == document {
            probe.set_settled(document);
            return Ok(captured);
        }
        last = Some(captured);
    }
    Ok(last.unwrap_or_default())
}

/// The settle's view of a tab: the main document, and `frame` (an iframe scope, or `None` to follow the main frame
/// when its id changes after a reattach) for the DOM.
pub(crate) struct PageProbe<'a> {
    pub page: &'a Arc<TabPage>,
    pub frame: Option<&'a str>,
}

impl Probe for PageProbe<'_> {
    fn recent(&self) -> bool {
        let Some(frame) = self.page.frame(&self.page.main_frame()) else { return false };
        frame.committed_at.is_some_and(|at| at.elapsed() < RECENT) && self.page.dialog().is_none()
    }

    fn document(&self) -> Option<u64> {
        self.page.frame(&self.page.main_frame()).map(|f| f.generation)
    }

    fn settled(&self) -> Option<u64> {
        *self.page.settled.lock().unwrap()
    }

    fn set_settled(&self, document: Option<u64>) {
        *self.page.settled.lock().unwrap() = document;
    }

    fn network_quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> impl Future<Output = DriverResult<NetQuiet>> + Send {
        let driver = self.page.driver().clone();
        async move {
            match tokio::time::timeout(max + SLACK, driver.network_quiet(quiet, max, disarm)).await {
                Ok(answer) => answer,
                Err(_) => Ok(NetQuiet { quiet: false, inflight: u32::MAX, since_last: Duration::ZERO }),
            }
        }
    }

    fn dom_quiet(&self, quiet: Duration, max: Duration) -> impl Future<Output = Option<u64>> + Send {
        let frame = self.frame.map(str::to_string).unwrap_or_else(|| self.page.main_frame());
        let page = self.page.clone();
        async move { wait_dom_quiet(&page, &frame, quiet, max).await }
    }

    fn legacy(&self, deadline: Instant) -> impl Future<Output = ()> + Send {
        settle_recent_navigation(self.page, deadline)
    }
}

/// Waits until `frame`'s DOM has been quiet for `quiet`, or `max` at most, returning the resulting DOM epoch.
/// On hidden tabs (where Chrome throttles page-side `setTimeout` to ~1 Hz without focus emulation), `helpers.domQuiet`
/// arms the tail `MutationObserver` and returns `{ epoch, hidden: true }` so Rust sleeps unthrottled and re-reads the
/// epoch instead of stalling on clamped page timers.
pub(crate) async fn wait_dom_quiet(page: &Arc<TabPage>, frame: &str, quiet: Duration, max: Duration) -> Option<u64> {
    let deadline = Instant::now() + max;
    let call = page.call_value(frame, "domQuiet", vec![v(quiet.as_millis() as u64), v(max.as_millis() as u64)], false);
    let answer = match tokio::time::timeout(max + SLACK, call).await {
        Ok(Ok(answer)) => answer,
        _ => return None,
    };
    let mut epoch = answer["epoch"].as_u64()?;
    if answer["hidden"].as_bool() != Some(true) {
        return Some(epoch);
    }
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Some(epoch);
        }
        tokio::time::sleep(quiet.min(left)).await;
        let check_limit = deadline.saturating_duration_since(Instant::now()) + SLACK;
        let next = match tokio::time::timeout(
            check_limit,
            page.call_value(frame, "domQuiet", vec![v(quiet.as_millis() as u64), v(0u64)], false),
        )
        .await
        {
            Ok(Ok(value)) => value,
            _ => return Some(epoch),
        };
        let Some(next_epoch) = next["epoch"].as_u64() else { return Some(epoch) };
        if next_epoch == epoch || next["hidden"].as_bool() != Some(true) {
            return Some(next_epoch);
        }
        epoch = next_epoch;
    }
}

/// Right after a navigation browse watched, pages often render their content from requests made after load (search
/// results, app shells). While the network is still busy, wait briefly for it to go quiet and the DOM to settle. A
/// document browse didn't see commit, or one older than 5 s, is captured at once; the wait is capped at about 1.4 s.
async fn settle_recent_navigation(page: &Arc<TabPage>, deadline: Instant) {
    let main = page.main_frame();
    let Some(frame) = page.frame(&main) else { return };
    let recent = frame.committed_at.map(|at| at.elapsed() < Duration::from_secs(5)).unwrap_or(false);
    if !recent || frame.lifecycle.is_empty() || frame.lifecycle.contains(&LoadState::NetworkIdle) || page.dialog().is_some() {
        return;
    }
    let left = deadline.saturating_duration_since(Instant::now());
    let cap = (left / 2).min(Duration::from_millis(1_000));
    let started = Instant::now();
    page.wait_until(cap, Duration::from_millis(100), |page| {
        page.lifecycle_has(&main, LoadState::NetworkIdle) || page.dialog().is_some()
    })
    .await;
    let quiet_max = cap.saturating_sub(started.elapsed()).max(Duration::from_millis(150)).min(Duration::from_millis(400));
    if page.dialog().is_none() {
        let _ = wait_dom_quiet(page, &main, QUIET, quiet_max).await;
    }
}

#[cfg(test)]
#[path = "settle_tests.rs"]
mod tests;
