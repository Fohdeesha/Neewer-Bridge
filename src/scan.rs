//! Discovery scanning, and the count of who is connected.
//!
//! A light the platform does not list has to be found by a scan. Scanning
//! competes with the connections for the radio, and on a cheap USB adapter a
//! permanent scan makes them drop, so one coordinator scans for the whole
//! bridge: only while a light needs it, and then in bursts (`scan_window_secs`
//! on, `scan_pause_secs` off).
//!
//! A light holds a [`SearchGuard`] while it is not connected. Most of the time
//! that is a slow one: a light the platform still lists is connected to
//! directly, and one that has been missing for an hour can wait a minute more.
//! Even then a burst runs now and again, because it is also what powers on an
//! adapter somebody turned off, and how the controller checks tell a deaf
//! controller from a quiet one (`controller.rs`). With no light connected there
//! is nothing to spare, and the slow ones get the configured pace too.
//!
//! A scan that cannot be started for [`SCAN_BLOCKED_AFTER`] while a light waits
//! goes to `recovery.rs`: no light can work around that.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use btleplug::platform::Adapter;
use tokio::sync::Notify;
use tokio::time::timeout;
use tracing::{debug, error, info, warn};

use crate::logging::{one_line, Repeats};
use crate::recovery::{Outcome, Problem, Recovery, Request, ASK_WITHIN};
use crate::{ble, clock};

/// How often the idle coordinator looks again by itself, in case a wake-up is
/// ever missed.
const IDLE_RECHECK: Duration = Duration::from_secs(5);
/// How long scans may fail to start, while a light is waiting, before recovery
/// is asked. Longer than a bluetoothd restart takes.
pub const SCAN_BLOCKED_AFTER: Duration = Duration::from_secs(120);
/// The least pause between bursts while nobody is in a hurry.
const SLOW_PAUSE: Duration = Duration::from_secs(60);
/// How long somebody who is not in a hurry waits for the first burst. A light
/// that drops is normally back by then, without a scan getting in its way.
const PATIENCE: Duration = Duration::from_secs(30);

/// A session this long has carried data. BlueZ can report a light ready that
/// has not sent a byte, and then ends the link within half a minute.
pub const CARRIED_DATA: Duration = Duration::from_secs(60);

/// How soon a [`SearchGuard`]'s holder needs its light found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hurry {
    /// At the configured pace.
    Yes,
    /// Whenever; see [`SLOW_PAUSE`].
    No,
}

/// How long discovery has been running in total, ever.
#[derive(Debug, Default)]
struct ScanTime {
    finished: Duration,
    since: Option<Instant>,
}

/// Who needs a scan, who is connected, and how long scans have run. Shared by
/// the light actors, the scan task and everything that reports on them.
#[derive(Debug)]
pub struct ScanCoordinator {
    /// Outstanding [`SearchGuard`]s, by [`Hurry`].
    hurried: AtomicUsize,
    patient: AtomicUsize,
    /// Pulsed when either changes.
    changed: Notify,
    /// Outstanding [`Hush`]es: no scan while there are any.
    hushed: AtomicUsize,
    /// Outstanding [`SessionGuard`]s. Not "nobody is searching": a light
    /// parked on a stale record is neither searching nor connected.
    connected: AtomicUsize,
    /// When the last session that carried data ended, or the run began.
    dark_from: Mutex<Instant>,
    scanned: Mutex<ScanTime>,
    /// The longest time from one whole burst to the next.
    longest_round: OnceLock<Duration>,
}

impl ScanCoordinator {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            hurried: AtomicUsize::new(0),
            patient: AtomicUsize::new(0),
            changed: Notify::new(),
            hushed: AtomicUsize::new(0),
            connected: AtomicUsize::new(0),
            dark_from: Mutex::new(clock::now()),
            scanned: Mutex::default(),
            longest_round: OnceLock::new(),
        })
    }

    /// Scan in bursts, at the configured pace, until the guard is dropped.
    pub fn begin_search(self: &Arc<Self>) -> SearchGuard {
        self.search(Hurry::Yes)
    }

    /// The same at a pace of the caller's choosing.
    pub fn search(self: &Arc<Self>, hurry: Hurry) -> SearchGuard {
        self.waiting(hurry).fetch_add(1, Ordering::SeqCst);
        self.changed.notify_one();
        SearchGuard { coord: Arc::clone(self), hurry }
    }

    /// The longest time from one whole burst to the next: how long a light that
    /// is there can go unheard for no reason of its own.
    pub fn longest_round(&self) -> Duration {
        self.longest_round.get().copied().unwrap_or(SLOW_PAUSE)
    }

    fn waiting(&self, hurry: Hurry) -> &AtomicUsize {
        match hurry {
            Hurry::Yes => &self.hurried,
            Hurry::No => &self.patient,
        }
    }

    /// How many need a scan at the configured pace.
    fn hurried(&self) -> usize {
        self.hurried.load(Ordering::SeqCst)
    }

    fn patient(&self) -> usize {
        self.patient.load(Ordering::SeqCst)
    }

    /// How many need a scan at all.
    pub fn searching(&self) -> usize {
        self.hurried() + self.patient()
    }

    /// Keep the radio free of scans until the guard is dropped, whoever is
    /// waiting for one: a light is being sent new firmware, which takes minutes
    /// and suffers from every pause.
    pub fn hush(self: &Arc<Self>) -> Hush {
        self.hushed.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_one();
        Hush(Arc::clone(self))
    }

    fn is_hushed(&self) -> bool {
        self.hushed.load(Ordering::SeqCst) > 0
    }

    /// Count a live session until the guard is dropped.
    pub fn begin_session(self: &Arc<Self>) -> SessionGuard {
        self.connected.fetch_add(1, Ordering::SeqCst);
        SessionGuard { coord: Arc::clone(self), began: clock::now() }
    }

    /// How many lights have a live session.
    pub fn connected(&self) -> usize {
        self.connected.load(Ordering::SeqCst)
    }

    /// How long no light has had one worth the name ([`CARRIED_DATA`]), in this
    /// run.
    pub fn dark_for(&self, now: Instant) -> Duration {
        let from = *self.dark_from.lock().unwrap_or_else(|p| p.into_inner());
        if self.connected() > 0 { Duration::ZERO } else { now.saturating_duration_since(from) }
    }

    /// How long discovery has been running in total. Only differences mean
    /// anything.
    pub fn scanned(&self, now: Instant) -> Duration {
        let t = self.scan_time();
        t.finished + t.since.map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    fn scan_time(&self) -> std::sync::MutexGuard<'_, ScanTime> {
        self.scanned.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn scanning(&self, on: bool, now: Instant) {
        let mut t = self.scan_time();
        if let Some(since) = t.since.take() {
            t.finished += now.saturating_duration_since(since);
        }
        t.since = on.then_some(now);
    }

    /// How long to leave between bursts now, `pause` being the configured one.
    fn pause(&self, pause: Duration) -> Duration {
        if self.hurried() > 0 || self.connected() == 0 {
            pause
        } else {
            pause.max(SLOW_PAUSE)
        }
    }

    /// Wait out a burst of `window`; returns whether it ran all of it. Cut
    /// short once everybody who was in a hurry has what they need, so that the
    /// scan does not compete with the connection that comes next, unless it has
    /// to be a `whole` one.
    async fn burst(&self, window: Duration, whole: bool) -> bool {
        let hurried = self.hurried() > 0;
        let over = tokio::time::sleep(window);
        tokio::pin!(over);
        loop {
            tokio::select! {
                _ = &mut over => return true,
                _ = self.changed.notified() => {
                    if self.is_hushed() || self.searching() == 0 || (hurried && !whole && self.hurried() == 0) {
                        return false;
                    }
                }
            }
        }
    }

    /// Wait until the next burst is due. Bursts keep their distance from the
    /// last one, whoever comes and goes in between. `waiting_since` says since
    /// when there has been somebody to scan for.
    async fn next_burst(&self, last_ended: Option<Instant>, waiting_since: &mut Option<Instant>, pause: Duration) {
        loop {
            let now = clock::now();
            let wait = if self.searching() == 0 {
                *waiting_since = None;
                IDLE_RECHECK
            } else if self.is_hushed() {
                IDLE_RECHECK
            } else {
                let waited = now.saturating_duration_since(*waiting_since.get_or_insert(now));
                let patience = if self.hurried() > 0 { Duration::ZERO } else { PATIENCE };
                let since_last = last_ended.map_or(Duration::MAX, |t| now.saturating_duration_since(t));
                let left = self.pause(pause).saturating_sub(since_last).max(patience.saturating_sub(waited));
                if left.is_zero() {
                    return;
                }
                left
            };
            let _ = timeout(wait, self.changed.notified()).await;
        }
    }
}

/// Held by whoever needs a light found; see [`ScanCoordinator::search`].
#[derive(Debug)]
pub struct SearchGuard {
    coord: Arc<ScanCoordinator>,
    hurry: Hurry,
}

impl SearchGuard {
    /// Change how soon the light is needed.
    pub fn set(&mut self, hurry: Hurry) {
        if self.hurry != hurry {
            self.coord.waiting(hurry).fetch_add(1, Ordering::SeqCst);
            self.coord.waiting(self.hurry).fetch_sub(1, Ordering::SeqCst);
            self.hurry = hurry;
            self.coord.changed.notify_one();
        }
    }
}

impl Drop for SearchGuard {
    fn drop(&mut self) {
        self.coord.waiting(self.hurry).fetch_sub(1, Ordering::SeqCst);
        self.coord.changed.notify_one();
    }
}

/// See [`ScanCoordinator::hush`].
#[derive(Debug)]
pub struct Hush(Arc<ScanCoordinator>);

impl Drop for Hush {
    fn drop(&mut self) {
        self.0.hushed.fetch_sub(1, Ordering::SeqCst);
        self.0.changed.notify_one();
    }
}

/// Held for the length of a session. Dropped on every way one can end, an
/// aborted task included.
#[derive(Debug)]
pub struct SessionGuard {
    coord: Arc<ScanCoordinator>,
    began: Instant,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let now = clock::now();
        if now.saturating_duration_since(self.began) >= CARRIED_DATA {
            *self.coord.dark_from.lock().unwrap_or_else(|p| p.into_inner()) = now;
        }
        self.coord.connected.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A run of scans that failed to start.
#[derive(Debug, Default)]
struct Blocked {
    since: Option<Instant>,
    last: Option<Instant>,
    /// Recovery is not asked again before this.
    ask_at: Option<Instant>,
}

impl Blocked {
    /// A start tried at `began` failed at `now`. One tried more than `gap` after
    /// the last failure is a new run: nothing needed a scan in between. Pure.
    fn failed(&mut self, began: Instant, now: Instant, gap: Duration) {
        if self.last.is_some_and(|l| began.saturating_duration_since(l) > gap) {
            *self = Self::default();
        }
        self.last = Some(now);
        self.since.get_or_insert(now);
    }

    /// Since when the run has lasted, if recovery should be asked now. Pure.
    fn recovery_due(&self, now: Instant) -> Option<Instant> {
        let since = self.since?;
        let due = self.ask_at.unwrap_or(since + SCAN_BLOCKED_AFTER);
        (now >= due).then_some(since)
    }
}

/// The scanner's own way to reach the platform, so the loop can be tested
/// without an adapter.
trait Radio: Send + Sync {
    fn start(&self) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
    fn stop(&self) -> impl std::future::Future<Output = ()> + Send;
}

impl Radio for Adapter {
    async fn start(&self) -> anyhow::Result<()> {
        ble::start_scan(self).await
    }

    async fn stop(&self) {
        let _ = ble::stop_scan(self).await;
    }
}

/// Start a scan. If one is somehow running already (a stop that did not take,
/// a stale one in the platform library) every start is refused until it is
/// stopped, so on a refusal: stop, and try once more. Not in the middle of a
/// reset, if one has begun in the meantime.
async fn start_clean(radio: &impl Radio, recovery: &Recovery) -> anyhow::Result<()> {
    if radio.start().await.is_ok() {
        return Ok(());
    }
    recovery.step_over().await;
    radio.stop().await;
    recovery.step_over().await;
    radio.start().await
}

/// Scan for whoever needs it, for ever: `window` on, `pause` off (`pause` = 0
/// is a permanent scan while a light is in a hurry).
pub async fn run(
    adapter: Adapter,
    coord: Arc<ScanCoordinator>,
    window: Duration,
    pause: Duration,
    recovery: Arc<Recovery>,
) {
    scan_loop(adapter, coord, window, pause, recovery).await
}

async fn scan_loop(
    radio: impl Radio,
    coord: Arc<ScanCoordinator>,
    window: Duration,
    pause: Duration,
    recovery: Arc<Recovery>,
) {
    // Between tries while a scan cannot be started.
    let retry = pause.max(IDLE_RECHECK);
    // Failures this far apart belong to different runs. Not "nobody needed a
    // scan in between": with an adapter that cannot scan, that comes and goes.
    let gap = retry.saturating_mul(3).max(Duration::from_secs(60));
    let slow = pause.max(SLOW_PAUSE);
    let _ = coord.longest_round.set(slow.saturating_add(window));
    let mut blocked = Blocked::default();
    let mut refusals = Repeats::default();
    let mut last_ended: Option<Instant> = None;
    let mut last_whole: Option<Instant> = None;
    let mut waiting_since = None;
    // The last start failed and somebody still waits: how patiently does not
    // matter then.
    let mut again = false;
    loop {
        if !std::mem::take(&mut again) {
            coord.next_burst(last_ended, &mut waiting_since, pause).await;
        }
        let began = clock::now();
        if recovery.step_over().await && coord.searching() == 0 {
            continue;
        }
        if let Err(e) = start_clean(&radio, &recovery).await {
            let now = clock::now();
            blocked.failed(began, now, gap);
            let error = one_line(&e);
            match refusals.due(&error, now) {
                Some(unlogged) => warn!(error = %error, unlogged, "a discovery scan failed to start; trying again"),
                None => debug!(error = %error, "a discovery scan failed to start again"),
            }
            if let Some(since) = blocked.recovery_due(now) {
                // While another problem's reset is being judged, go on trying:
                // it may take a scan to see that it has helped.
                if !recovery.is_busy() && unblock(&radio, &coord, &recovery, &mut blocked, since).await {
                    refusals.clear();
                    last_ended = None;
                    continue;
                }
            }
            blocked.last = Some(clock::now());
            // Not `next_burst`: whoever is searching may give up and start over
            // every few seconds here, and each would be another try.
            tokio::time::sleep(retry).await;
            last_ended = None;
            again = coord.searching() > 0;
            continue;
        }
        if let Some(since) = std::mem::take(&mut blocked).since {
            refusals.clear();
            info!(after_secs = clock::now().saturating_duration_since(since).as_secs(), "discovery scans start again");
        }
        coord.scanning(true, clock::now());
        debug!(searching = coord.searching(), hurried = coord.hurried(), "discovery scan: on");
        // Those in no hurry need a whole one now and then, however often the
        // others have theirs cut short.
        let whole = coord.patient() > 0
            && last_whole.is_none_or(|t| clock::now().saturating_duration_since(t) >= slow);
        let ran_whole = coord.burst(window, whole).await;
        coord.scanning(false, clock::now());
        recovery.step_over().await;
        radio.stop().await;
        let now = clock::now();
        debug!("discovery scan: off");
        last_ended = Some(now);
        if ran_whole {
            last_whole = Some(now);
        }
    }
}

/// Scans have not started for a while: ask for a reset. Returns whether they
/// start again.
async fn unblock(
    radio: &impl Radio,
    coord: &ScanCoordinator,
    recovery: &Recovery,
    blocked: &mut Blocked,
    since: Instant,
) -> bool {
    if blocked.ask_at.is_none() {
        error!(
            failing_secs = clock::now().saturating_duration_since(since).as_secs(),
            searching = coord.searching(),
            "discovery scans have not been able to start while a light is waiting — no missing \
             light can be found"
        );
    }
    let still_blocked = |_| async {
        let started = start_clean(radio, recovery).await.is_ok();
        if started {
            radio.stop().await;
        }
        !started
    };
    let request = Request { problem: Problem::ScanBlocked, subject: "discovery scan", since };
    let outcome = recovery.recover(request, still_blocked).await;
    let now = clock::now();
    let (first, wait) = (blocked.ask_at.is_none(), IDLE_RECHECK);
    match outcome {
        Outcome::AlreadyClear | Outcome::Cleared(_) => {
            info!(blocked_secs = now.saturating_duration_since(since).as_secs(), "discovery scans start again");
            *blocked = Blocked::default();
            return true;
        }
        Outcome::StillBad | Outcome::CouldNotRun => {
            error!(
                "discovery scans still cannot start; the bridge will try again later (check the \
                 adapter: `bluetoothctl show`, `dmesg`)"
            );
            blocked.ask_at = Some(now + wait);
        }
        Outcome::NotDue(left) => {
            if first {
                info!(wait_secs = left.as_secs(), "the next reset is not due yet");
            }
            blocked.ask_at = Some(now + left.min(ASK_WITHIN).max(wait));
        }
        Outcome::Disabled => {
            if first {
                warn!(
                    "stale_link_recovery = \"off\", so the adapter is left alone; reset it by hand \
                     (`bluetoothctl power off`, then `power on`) or restart bluetoothd"
                );
            }
            blocked.ask_at = Some(now + Repeats::EVERY);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::RecoveryMode;

    const SEC: Duration = Duration::from_secs(1);
    const WINDOW: Duration = Duration::from_secs(8);
    const PAUSE: Duration = Duration::from_secs(15);

    /// A radio that writes down when scans started and stopped.
    #[derive(Clone, Default)]
    struct FakeRadio(Arc<Mutex<RadioLog>>);

    #[derive(Default)]
    struct RadioLog {
        on: bool,
        /// While this is set starts fail, each after so long.
        failing: Option<Duration>,
        starts: Vec<Instant>,
        tries: usize,
        on_for: Vec<Duration>,
    }

    impl Radio for FakeRadio {
        async fn start(&self) -> anyhow::Result<()> {
            let failing = {
                let mut log = self.0.lock().unwrap();
                log.tries += 1;
                log.failing
            };
            if let Some(after) = failing {
                tokio::time::sleep(after).await;
                anyhow::bail!("org.bluez.Error.NotReady");
            }
            let mut log = self.0.lock().unwrap();
            anyhow::ensure!(!log.on, "Operation already in progress");
            log.on = true;
            log.starts.push(clock::now());
            Ok(())
        }

        async fn stop(&self) {
            let mut log = self.0.lock().unwrap();
            if std::mem::take(&mut log.on) {
                let started = *log.starts.last().unwrap();
                log.on_for.push(clock::now() - started);
            }
        }
    }

    impl FakeRadio {
        fn starts(&self) -> usize {
            self.0.lock().unwrap().starts.len()
        }

        fn tries(&self) -> usize {
            self.0.lock().unwrap().tries
        }

        fn is_on(&self) -> bool {
            self.0.lock().unwrap().on
        }

        fn fail(&self, after: Option<Duration>) {
            self.0.lock().unwrap().failing = after;
        }
    }

    fn scanner(mode: RecoveryMode) -> (FakeRadio, Arc<ScanCoordinator>, tokio::task::JoinHandle<()>) {
        let (radio, coord) = (FakeRadio::default(), ScanCoordinator::new());
        let recovery =
            Arc::new(Recovery::new(mode, "hci0".into(), Default::default(), coord.clone(), Default::default()));
        let task = tokio::spawn(scan_loop(radio.clone(), coord.clone(), WINDOW, PAUSE, recovery));
        (radio, coord, task)
    }

    #[test]
    fn guards_count_who_needs_a_scan_and_how_soon() {
        let c = ScanCoordinator::new();
        assert_eq!((c.searching(), c.hurried()), (0, 0));
        let a = c.begin_search();
        let mut b = c.search(Hurry::No);
        assert_eq!((c.searching(), c.hurried()), (2, 1));
        b.set(Hurry::Yes);
        b.set(Hurry::Yes);
        assert_eq!((c.searching(), c.hurried()), (2, 2));
        b.set(Hurry::No);
        drop(a);
        assert_eq!((c.searching(), c.hurried()), (1, 0));
        drop(b);
        assert_eq!((c.searching(), c.hurried()), (0, 0));
    }

    #[tokio::test]
    async fn sessions_are_counted_apart_and_an_aborted_one_is_not_left_behind() {
        let c = ScanCoordinator::new();
        let session = c.begin_session();
        assert_eq!((c.connected(), c.searching()), (1, 0));
        drop(session);
        let held = c.clone();
        let task = tokio::spawn(async move {
            let _session = held.begin_session();
            std::future::pending::<()>().await;
        });
        while c.connected() == 0 {
            tokio::task::yield_now().await;
        }
        task.abort();
        let _ = task.await;
        assert_eq!(c.connected(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn it_is_dark_from_the_start_of_the_run_or_the_end_of_the_last_session() {
        let c = ScanCoordinator::new();
        tokio::time::sleep(30 * SEC).await;
        assert_eq!(c.dark_for(clock::now()), 30 * SEC);
        let (one, other) = (c.begin_session(), c.begin_session());
        tokio::time::sleep(CARRIED_DATA).await;
        drop(one);
        assert_eq!(c.dark_for(clock::now()), Duration::ZERO, "one is still connected");
        tokio::time::sleep(10 * SEC).await;
        drop(other);
        tokio::time::sleep(5 * SEC).await;
        assert_eq!(c.dark_for(clock::now()), 5 * SEC);
        // A session that was over in a moment changes nothing.
        let moment = c.begin_session();
        tokio::time::sleep(3 * SEC).await;
        drop(moment);
        assert_eq!(c.dark_for(clock::now()), 8 * SEC);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_scanned_for_while_nobody_asks() {
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        tokio::time::sleep(3600 * SEC).await;
        assert_eq!(radio.starts(), 0);
        assert_eq!(coord.scanned(clock::now()), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_light_in_a_hurry_gets_bursts_at_the_configured_pace() {
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        let _guard = coord.begin_search();
        tokio::time::sleep(230 * SEC).await;
        assert_eq!(radio.starts(), 10, "one every 8 + 15 s, the first at once");
        assert_eq!(coord.scanned(clock::now()), 10 * WINDOW);
        assert!(!radio.is_on());
    }

    #[tokio::test(start_paused = true)]
    async fn an_update_keeps_the_radio_to_itself() {
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        let _guard = coord.begin_search();
        tokio::time::sleep(2 * SEC).await;
        assert!(radio.is_on());
        // It ends the scan that is running, and none starts for as long as it takes.
        let (one, other) = (coord.hush(), coord.hush());
        tokio::time::sleep(SEC / 2).await;
        assert!(!radio.is_on());
        tokio::time::sleep(400 * SEC).await;
        drop(one);
        tokio::time::sleep(400 * SEC).await;
        assert_eq!(radio.starts(), 1, "one of the two still holds it");
        drop(other);
        tokio::time::sleep(WINDOW + PAUSE).await;
        assert!(radio.starts() > 1, "and then the search goes on");
    }

    #[tokio::test(start_paused = true)]
    async fn a_patient_one_costs_a_burst_a_minute_until_somebody_hurries() {
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        let _working = coord.begin_session();
        let _patient = coord.search(Hurry::No);
        tokio::time::sleep(PATIENCE - SEC).await;
        assert_eq!(radio.starts(), 0, "a light that just dropped gets to reconnect in peace");
        tokio::time::sleep(651 * SEC).await;
        assert_eq!(radio.starts(), 10, "one every 8 + 60 s");
        // The web page looks for new lights: the ordinary pace, from now on
        // rather than after the long pause.
        tokio::time::sleep(20 * SEC).await;
        let hurried = coord.begin_search();
        tokio::time::sleep(SEC).await;
        assert!(radio.is_on());
        tokio::time::sleep(92 * SEC).await;
        assert_eq!(radio.starts(), 15);
        drop(hurried);
    }

    #[tokio::test(start_paused = true)]
    async fn with_nothing_connected_there_is_nothing_to_spare() {
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        let _patient = coord.search(Hurry::No);
        tokio::time::sleep(PATIENCE + 229 * SEC).await;
        assert_eq!(radio.starts(), 10, "the configured pace, after the first wait");
    }

    #[tokio::test(start_paused = true)]
    async fn a_light_missing_for_long_gets_whole_bursts_beside_one_that_flaps() {
        // The flapping one has to be found again every ten seconds, is found a
        // second into the burst, and wants the scan out of its way.
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        let _working = coord.begin_session();
        let _missing = coord.search(Hurry::No);
        let (c, on) = (coord.clone(), radio.clone());
        let _flapping = tokio::spawn(async move {
            let mut guard = c.search(Hurry::No);
            loop {
                guard.set(Hurry::Yes);
                while !on.is_on() {
                    tokio::time::sleep(SEC / 10).await;
                }
                tokio::time::sleep(SEC).await;
                guard.set(Hurry::No);
                tokio::time::sleep(10 * SEC).await;
            }
        });
        tokio::time::sleep(3600 * SEC).await;
        let on_for = radio.0.lock().unwrap().on_for.clone();
        let whole = on_for.iter().filter(|d| **d >= WINDOW).count();
        assert!((40..=60).contains(&whole), "{whole} whole ones of {} in an hour", on_for.len());
        assert!(on_for.len() >= 180, "the flapping one still gets its own: {}", on_for.len());
    }

    #[tokio::test(start_paused = true)]
    async fn coming_and_going_does_not_shorten_the_pause() {
        // A light that connects and drops every two seconds, all day, and
        // starts looking again each time.
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        for _ in 0..600 {
            let guard = coord.begin_search();
            tokio::time::sleep(SEC).await;
            drop(guard);
            tokio::time::sleep(SEC).await;
        }
        let starts = radio.0.lock().unwrap().starts.clone();
        assert!(starts.len() <= 1200 / 15 + 1, "{} bursts in 20 min", starts.len());
        assert!(starts.windows(2).all(|w| w[1] - w[0] >= PAUSE));
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_ends_when_everybody_in_a_hurry_has_been_served() {
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        let _working = coord.begin_session();
        let mut guard = coord.begin_search();
        tokio::time::sleep(2 * SEC).await;
        assert!(radio.is_on());
        guard.set(Hurry::No); // found; it connects next
        tokio::time::sleep(SEC).await;
        assert!(!radio.is_on(), "the scan must not compete with the connect");
        // With nobody in a hurry a burst runs its whole length, which is what
        // the deaf check counts on.
        tokio::time::sleep(70 * SEC).await;
        assert_eq!(radio.0.lock().unwrap().on_for, [2 * SEC, WINDOW]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_scan_left_running_by_somebody_is_cleared_first() {
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        {
            let mut log = radio.0.lock().unwrap();
            log.on = true;
            log.starts.push(clock::now());
        }
        let _guard = coord.begin_search();
        tokio::time::sleep(SEC).await;
        assert_eq!(radio.starts(), 2, "stopped, then started");
        assert!(radio.is_on());
    }

    #[tokio::test(start_paused = true)]
    async fn a_scan_that_cannot_start_is_tried_once_a_pause_and_ends_quietly() {
        let (radio, coord, _task) = scanner(RecoveryMode::Off);
        radio.fail(Some(Duration::ZERO));
        // Lights whose connects fail at once come and go all the time.
        let c = coord.clone();
        let _flapping = tokio::spawn(async move {
            loop {
                let guard = c.begin_search();
                tokio::time::sleep(SEC).await;
                drop(guard);
                tokio::time::sleep(SEC).await;
            }
        });
        tokio::time::sleep(600 * SEC).await;
        let tries = radio.tries();
        assert!(tries <= 2 * (600 / 15 + 2) + 4, "{tries} tries in 10 min");
        radio.fail(None);
        tokio::time::sleep(30 * SEC).await;
        assert!(radio.starts() >= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn scans_that_cannot_start_get_a_reset_however_slowly_they_fail() {
        for (pause, fails_after) in [0, 15, 60].into_iter().flat_map(|p| [0, 5, 10, 30].map(|f| (p, f))) {
            for hurry in [Hurry::Yes, Hurry::No] {
                let (radio, coord) = (FakeRadio::default(), ScanCoordinator::new());
                radio.fail(Some(fails_after * SEC));
                let cured = radio.clone();
                let recovery =
                    Recovery::new(RecoveryMode::Auto, "hci0".into(), Default::default(), coord.clone(), Default::default())
                        .carrying_out(move |_| {
                            cured.fail(None);
                            Ok(())
                        });
                let task = tokio::spawn(scan_loop(radio.clone(), coord.clone(), WINDOW, pause * SEC, Arc::new(recovery)));
                let _light = coord.search(hurry);
                tokio::time::sleep(600 * SEC).await;
                assert!(radio.starts() > 0, "none in 10 min: pause {pause}, {hurry:?}, failing after {fails_after} s");
                task.abort();
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_adapter_is_left_alone_while_it_is_being_reset() {
        let (radio, coord) = (FakeRadio::default(), ScanCoordinator::new());
        let recovery =
            Recovery::new(RecoveryMode::Off, "hci0".into(), Default::default(), coord.clone(), Default::default())
                .carrying_out(|_| Ok(()))
                .taking(20 * SEC);
        let recovery = Arc::new(recovery);
        let _task = tokio::spawn(scan_loop(radio.clone(), coord.clone(), WINDOW, PAUSE, recovery.clone()));
        let reset = || {
            let recovery = recovery.clone();
            tokio::spawn(async move { recovery.reset_now("test").await })
        };
        let light = coord.begin_search();
        tokio::time::sleep(5 * SEC).await;
        assert!(radio.is_on());
        reset();
        tokio::time::sleep(19 * SEC).await;
        assert!(radio.is_on(), "a scan is not ended in the middle of one");
        assert_eq!(coord.scanned(clock::now()), WINDOW, "nor does it count as one that hears nothing");
        tokio::time::sleep(2 * SEC).await;
        assert!(!radio.is_on());
        // The next one is due 15 s after that.
        tokio::time::sleep(12 * SEC).await;
        reset();
        tokio::time::sleep(19 * SEC).await;
        assert_eq!(radio.starts(), 1, "none is started in the middle of one");
        tokio::time::sleep(2 * SEC).await;
        assert_eq!(radio.starts(), 2);
        // Whoever was waiting may be gone by then.
        tokio::time::sleep(21 * SEC).await;
        reset();
        tokio::time::sleep(5 * SEC).await;
        drop(light);
        tokio::time::sleep(60 * SEC).await;
        assert_eq!(radio.starts(), 2);
        // One that is being started when it begins, and fails over it, is tried
        // again after it.
        radio.fail(Some(5 * SEC));
        let _light = coord.begin_search();
        tokio::time::sleep(SEC).await;
        let tries = radio.tries();
        reset();
        tokio::time::sleep(19 * SEC).await;
        assert_eq!(radio.tries(), tries);
        radio.fail(None);
        tokio::time::sleep(2 * SEC).await;
        assert_eq!((radio.tries(), radio.starts()), (tries + 1, 3));
    }

    #[test]
    fn recovery_is_asked_after_two_minutes_of_failures_in_one_run() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let gap = Duration::from_secs(60);
        let mut b = Blocked::default();
        assert_eq!(b.recovery_due(at(10_000)), None, "nothing has failed");
        for s in (0..=120).step_by(15) {
            b.failed(at(s), at(s), gap);
            assert_eq!(b.recovery_due(at(s)), (s >= 120).then_some(t0), "at {s} s");
        }
        // Told to wait: not before then.
        b.ask_at = Some(at(700));
        b.failed(at(135), at(135), gap);
        assert_eq!(b.recovery_due(at(699)), None);
        assert_eq!(b.recovery_due(at(700)), Some(t0));
        // One that took its time to fail belongs to the same run.
        b.failed(at(135 + 60), at(135 + 200), gap);
        assert_eq!(b.since, Some(t0));
        // One tried long after the last failure is a new run.
        (b.last, b.ask_at) = (Some(at(135)), Some(at(700)));
        b.failed(at(135 + 61), at(135 + 61), gap);
        assert_eq!(b.since, Some(at(196)));
        assert_eq!(b.recovery_due(at(196 + 119)), None);
        assert_eq!(b.recovery_due(at(196 + 120)), Some(at(196)));
    }
}
