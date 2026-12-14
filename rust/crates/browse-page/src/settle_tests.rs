use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

/// A scripted tab: answers are popped in order; the last one repeats.
#[derive(Default)]
struct Fake {
    recent: bool,
    /// Answers to network_quiet(120 ms, …), the wait.
    waits: Mutex<VecDeque<DriverResult<NetQuiet>>>,
    /// In-flight counts for network_quiet(0, 0), the verify.
    verifies: Mutex<VecDeque<u32>>,
    epochs: Mutex<VecDeque<Option<u64>>>,
    documents: Mutex<VecDeque<u64>>,
    settled: Mutex<Option<u64>>,
    legacy: AtomicU32,
    wait_calls: Mutex<Vec<Duration>>,
    /// The `disarm` mode of each verify.
    verify_calls: Mutex<Vec<NetQuietDisarm>>,
    dom_calls: AtomicU32,
}

fn next<T: Clone>(queue: &Mutex<VecDeque<T>>, default: T) -> T {
    let mut queue = queue.lock().unwrap();
    if queue.len() > 1 { queue.pop_front().unwrap() } else { queue.front().cloned().unwrap_or(default) }
}

impl Fake {
    fn recent() -> Fake {
        Fake { recent: true, ..Fake::default() }
    }
    fn waits(self, answers: Vec<DriverResult<NetQuiet>>) -> Fake {
        *self.waits.lock().unwrap() = answers.into();
        self
    }
    fn verifies(self, inflight: &[u32]) -> Fake {
        *self.verifies.lock().unwrap() = inflight.iter().copied().collect();
        self
    }
    fn epochs(self, epochs: &[Option<u64>]) -> Fake {
        *self.epochs.lock().unwrap() = epochs.iter().copied().collect();
        self
    }
    fn waited(&self) -> usize {
        self.wait_calls.lock().unwrap().len()
    }
    fn verified(&self) -> Vec<NetQuietDisarm> {
        self.verify_calls.lock().unwrap().clone()
    }
}

impl Probe for Fake {
    fn recent(&self) -> bool {
        self.recent
    }
    fn document(&self) -> Option<u64> {
        Some(next(&self.documents, 1))
    }
    fn settled(&self) -> Option<u64> {
        *self.settled.lock().unwrap()
    }
    fn set_settled(&self, document: Option<u64>) {
        *self.settled.lock().unwrap() = document;
    }
    fn network_quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> impl Future<Output = DriverResult<NetQuiet>> + Send {
        let answer = if quiet.is_zero() && max.is_zero() {
            self.verify_calls.lock().unwrap().push(disarm);
            Ok(NetQuiet { quiet: false, inflight: next(&self.verifies, 0), since_last: Duration::ZERO })
        } else {
            assert_eq!(disarm, NetQuietDisarm::Never, "only the verify disarms");
            self.wait_calls.lock().unwrap().push(max);
            match self.waits.lock().unwrap().pop_front() {
                Some(Err(_)) => Err(DriverError::Unsupported("network_quiet")),
                _ => Ok(NetQuiet { quiet: true, inflight: 0, since_last: QUIET }),
            }
        };
        async move { answer }
    }
    fn dom_quiet(&self, _quiet: Duration, _max: Duration) -> impl Future<Output = Option<u64>> + Send {
        self.dom_calls.fetch_add(1, Ordering::SeqCst);
        let epoch = next(&self.epochs, Some(1));
        async move { epoch }
    }
    fn legacy(&self, _deadline: Instant) -> impl Future<Output = ()> + Send {
        self.legacy.fetch_add(1, Ordering::SeqCst);
        async {}
    }
}

/// Runs the settle with captures reporting `epochs` in order; returns each capture's `first` flag and the result.
async fn run(fake: &Fake, legacy: bool, budget: Duration, epochs: &[Option<u64>]) -> (Vec<bool>, Capture) {
    let epochs = Mutex::new(epochs.iter().copied().collect::<VecDeque<_>>());
    let calls = Mutex::new(Vec::new());
    let capture = settled(fake, legacy, Instant::now() + budget, |first| {
        let mut calls = calls.lock().unwrap();
        calls.push(first);
        let capture = Capture { epoch: next(&epochs, Some(1)), notes: vec![format!("capture {}", calls.len())], ..Capture::default() };
        async move { Ok(capture) }
    })
    .await
    .unwrap();
    (calls.into_inner().unwrap(), capture)
}

const TEN_S: Duration = Duration::from_secs(10);

#[test]
fn only_legacy_selects_the_legacy_wait() {
    assert!(is_legacy(Some(" Legacy ")));
    assert!(!is_legacy(None));
    assert!(!is_legacy(Some("quiet")));
}

#[tokio::test]
async fn an_old_document_is_captured_at_once() {
    let fake = Fake::default();
    assert_eq!(run(&fake, false, TEN_S, &[Some(1)]).await.0, vec![true]);
    assert_eq!((fake.waited(), fake.dom_calls.load(Ordering::SeqCst), fake.legacy.load(Ordering::SeqCst)), (0, 0, 0));
}

#[tokio::test]
async fn quiet_and_unchanged_captures_once_and_disarms() {
    let fake = Fake::recent();
    let (calls, capture) = run(&fake, false, TEN_S, &[Some(1)]).await;
    assert_eq!((calls, capture.notes), (vec![true], vec!["capture 1".to_string()]));
    let max = fake.wait_calls.lock().unwrap()[0];
    assert!(max <= MAX_BUDGET && max > Duration::from_millis(900), "budget {max:?}");
    assert_eq!(fake.verified(), vec![NetQuietDisarm::IfIdle], "the final verify disarms the extension's watch");
    assert_eq!(fake.legacy.load(Ordering::SeqCst), 0);
    assert_eq!(fake.settled(), Some(1));
}

#[tokio::test]
async fn a_settled_document_is_captured_at_once() {
    let fake = Fake::recent();
    run(&fake, false, TEN_S, &[Some(1)]).await;
    let (calls, _) = run(&fake, false, TEN_S, &[Some(1)]).await;
    assert_eq!(calls, vec![true]);
    assert_eq!((fake.waited(), fake.verified().len(), fake.dom_calls.load(Ordering::SeqCst)), (1, 1, 1), "no second wait");
    // A new document settles again.
    *fake.documents.lock().unwrap() = VecDeque::from([2]);
    run(&fake, false, TEN_S, &[Some(1)]).await;
    assert_eq!((fake.waited(), fake.settled()), (2, Some(2)));
}

#[tokio::test]
async fn the_budget_is_half_the_time_left() {
    let fake = Fake::recent();
    run(&fake, false, Duration::from_millis(600), &[Some(1)]).await;
    let max = fake.wait_calls.lock().unwrap()[0];
    assert!(max <= Duration::from_millis(300) && max > Duration::from_millis(200), "budget {max:?}");
}

#[tokio::test]
async fn legacy_setting_keeps_the_earlier_wait() {
    for fake in [Fake::recent(), Fake::default()] {
        assert_eq!(run(&fake, true, TEN_S, &[Some(1)]).await.0, vec![true]);
        assert_eq!(fake.legacy.load(Ordering::SeqCst), 1);
        assert_eq!((fake.waited(), fake.verified().len(), fake.settled()), (0, 0, None));
    }
}

#[tokio::test]
async fn unsupported_falls_back_to_the_earlier_wait() {
    let fake = Fake::recent().waits(vec![Err(DriverError::Unsupported("network_quiet"))]);
    assert_eq!(run(&fake, false, TEN_S, &[Some(1)]).await.0, vec![true], "one capture, which may take its own wait");
    assert_eq!(fake.legacy.load(Ordering::SeqCst), 1);
    assert_eq!((fake.verified().len(), fake.settled()), (0, None));
}

#[tokio::test]
async fn a_dom_change_before_the_capture_retries_without_disarming() {
    // domQuiet answered epoch 1, but the capture ran at epoch 2: the DOM changed in between.
    let fake = Fake::recent().epochs(&[Some(1), Some(2)]);
    let (calls, capture) = run(&fake, false, TEN_S, &[Some(2)]).await;
    assert_eq!((calls, capture.notes), (vec![true, false], vec!["capture 2".to_string()]), "only the first pass may take capture's own wait");
    assert_eq!(fake.verified(), vec![NetQuietDisarm::Never, NetQuietDisarm::IfIdle]);
}

#[tokio::test]
async fn a_request_in_flight_after_the_capture_retries() {
    // The extension disarms only on an idle answer, so the retry's wait is still answered.
    let fake = Fake::recent().verifies(&[2, 0]);
    let (calls, capture) = run(&fake, false, TEN_S, &[Some(1)]).await;
    assert_eq!((calls, capture.notes), (vec![true, false], vec!["capture 2".to_string()]));
    assert_eq!(fake.verified(), vec![NetQuietDisarm::IfIdle, NetQuietDisarm::IfIdle]);
}

#[tokio::test]
async fn a_busy_page_stops_after_three_passes_and_disarms() {
    let fake = Fake::recent().verifies(&[5]);
    let (calls, capture) = run(&fake, false, TEN_S, &[Some(1)]).await;
    assert_eq!((calls, capture.notes), (vec![true, false, false], vec!["capture 3".to_string()]));
    assert_eq!(fake.waited(), 3);
    assert_eq!(fake.verified(), vec![NetQuietDisarm::IfIdle, NetQuietDisarm::IfIdle, NetQuietDisarm::Always]);
    assert_eq!(fake.settled(), Some(1));
}

#[tokio::test]
async fn an_exhausted_budget_returns_and_disarms() {
    let fake = Fake::recent().verifies(&[5]);
    let (calls, capture) = run(&fake, false, Duration::ZERO, &[Some(1)]).await;
    assert_eq!((calls, capture.notes), (vec![true], vec!["capture 1".to_string()]));
    assert_eq!(fake.waited(), 1);
    assert_eq!(fake.verified(), vec![NetQuietDisarm::Always]);
    assert_eq!(fake.settled(), Some(1));
}

#[test]
fn every_capture_reports_its_dom_epoch() {
    let capture: Capture = serde_json::from_value(serde_json::json!({ "entries": [], "epoch": 7 })).unwrap();
    assert_eq!(capture.epoch, Some(7));
    let source = crate::scripts::helpers();
    assert!(source.contains("domQuiet(quietMs, maxMs)"));
    assert_eq!(source.matches("withEpoch(domEpoch(), capture(").count(), 4);
}
#[derive(Clone, Copy)]
enum NetReply { Inflight(u32), Unsupported, Err }

struct FakeNeedsSettle {
    eligible: bool,
    dom: Mutex<VecDeque<Option<DomQuietReply>>>,
    net: Mutex<VecDeque<NetReply>>,
    polls: AtomicU32,
    waits: AtomicU32,
}

impl FakeNeedsSettle {
    fn new(eligible: bool, epochs: &[u64], net: Vec<NetReply>) -> Self {
        let dom = epochs.iter().map(|&epoch| Some(DomQuietReply { epoch, hidden: true, scripts: true })).collect();
        Self { eligible, dom: Mutex::new(dom), net: Mutex::new(net.into()), polls: 0.into(), waits: 0.into() }
    }
    fn counts(&self) -> (u32, u32) { (self.polls.load(Ordering::SeqCst), self.waits.load(Ordering::SeqCst)) }
}

impl NeedsSettleProbe for FakeNeedsSettle {
    fn try_claim_hidden_wake(&self) -> bool { self.eligible }
    fn has_dialog(&self) -> bool { false }
    fn dom_quiet_raw(&self, _: Duration, _: Duration) -> impl Future<Output = Option<DomQuietReply>> + Send {
        let reply = next(&self.dom, None);
        async move { reply }
    }
    fn network_quiet(&self, quiet: Duration, max: Duration, _: NetQuietDisarm) -> impl Future<Output = DriverResult<NetQuiet>> + Send {
        let reply = if quiet.is_zero() && max.is_zero() {
            self.polls.fetch_add(1, Ordering::SeqCst);
            match next(&self.net, NetReply::Inflight(0)) {
                NetReply::Inflight(inflight) => Ok(NetQuiet { quiet: inflight == 0, inflight, since_last: Duration::ZERO }),
                NetReply::Unsupported => Err(DriverError::Unsupported("network_quiet")),
                NetReply::Err => Err(DriverError::Protocol("transport failed".into())),
            }
        } else {
            self.waits.fetch_add(1, Ordering::SeqCst);
            Ok(NetQuiet { quiet: true, inflight: 0, since_last: QUIET })
        };
        async move { reply }
    }
}

#[tokio::test]
async fn hidden_scripted_shell_wake_settle_and_bailout_paths() {
    // Late fetch wakes shell and settles via network_quiet.
    let fake = FakeNeedsSettle::new(true, &[1], vec![NetReply::Inflight(0), NetReply::Inflight(1)]);
    assert!(wait_needs_settle_with(&fake, Some(1), Duration::from_millis(800)).await && fake.counts() == (2, 1));
    // No activity before budget keeps initial capture within budget.
    let fake = FakeNeedsSettle::new(true, &[1], vec![NetReply::Inflight(0)]);
    let t = Instant::now();
    assert!(!wait_needs_settle_with(&fake, Some(1), Duration::from_millis(160)).await && t.elapsed() < Duration::from_millis(400) && fake.counts().1 == 0);
    // Unsupported network_quiet stops polling network and still wakes on DOM change.
    let fake = FakeNeedsSettle::new(true, &[1, 1, 2, 2], vec![NetReply::Unsupported]);
    assert!(wait_needs_settle_with(&fake, Some(1), Duration::from_millis(800)).await && fake.counts() == (1, 0));
    // Real probe error stops early and keeps initial capture.
    let fake = FakeNeedsSettle::new(true, &[1], vec![NetReply::Err]);
    let t = Instant::now();
    assert!(!wait_needs_settle_with(&fake, Some(1), Duration::from_millis(800)).await && fake.counts().0 == 1 && t.elapsed() < Duration::from_millis(100));
    // Already-settled document skips extended wake.
    let fake = FakeNeedsSettle::new(false, &[1], vec![NetReply::Inflight(1)]);
    let t = Instant::now();
    assert!(!wait_needs_settle_with(&fake, Some(1), Duration::from_millis(2_000)).await && fake.counts().0 == 0 && t.elapsed() < Duration::from_millis(350));
    // Gap mutation between capture() and domQuiet() wakes immediately without network polling.
    let fake = FakeNeedsSettle::new(true, &[2, 2], vec![NetReply::Inflight(0)]);
    let t = Instant::now();
    assert!(wait_needs_settle_with(&fake, Some(1), Duration::from_millis(1_500)).await && fake.counts().0 == 0 && t.elapsed() < Duration::from_millis(400));
}
