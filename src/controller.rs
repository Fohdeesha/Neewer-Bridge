//! Is the Bluetooth controller doing its job?
//!
//! It can fail, or the kernel's side of it can, in four ways that BlueZ does not
//! notice. Every call the bridge makes goes on succeeding, every light on its
//! own just looks connected, or missing, and the house stays dark:
//!
//! - it stops passing traffic ([`Stalled`]),
//! - it stops hearing ([`Deaf`]),
//! - scans never reach it ([`DiscoveryStuck`]),
//! - the kernel never finishes closing a light's connection ([`Closing`]).
//!
//! What gives each away is the kernel's own bookkeeping (`hci.rs`, `links.rs`).
//! Each check is a small type that turns [`Reading`]s into a verdict and says
//! what would prove a cure ([`Check`]). The rest is the same for all of them and
//! exists once, in [`watch`]: read, report, ask recovery for a reset, and keep
//! reading while that runs.
//!
//! Linux only. On Windows each light's own GATT read shows a dead link.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, error, info, trace, warn};

use crate::hci::{self, Adverts, Counters, Heard, KernelConn};
use crate::links::{self, KernelLinks, FRESH_READING_WAIT};
use crate::logging::Repeats;
use crate::recovery::{self, Outcome, Problem, Recovery, Request};
use crate::scan::ScanCoordinator;
use crate::{ble, clock};

/// How often the readings are taken.
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// How long writes may go unsent before the controller counts as stalled. Twice
/// the kernel's own 45 s timer for this, so a slow or dying link cannot get
/// here on a controller that works.
pub const STALLED_AFTER: Duration = Duration::from_secs(90);
/// How long a controller may hear nothing while no light is connected before it
/// counts as deaf, and how much of that must have been spent scanning: more than
/// one burst, because a weak light can be missed in one.
pub const DEAF_AFTER: Duration = Duration::from_secs(60);
/// The same while something other than a light is connected. That should prove
/// that it hears, but a dead controller does not report the end of a link.
const DEAF_AFTER_LINKED: Duration = Duration::from_secs(10 * 60);
const DEAF_SCANNED: Duration = Duration::from_secs(12);
/// Where silences are normal, it takes this many times the longest there has
/// been, up to a limit.
const DEAF_FACTOR: u32 = 4;
const DEAF_SCANNED_MOST: Duration = Duration::from_secs(60);
/// How long scans may be accepted without one command reaching the controller.
/// Each should send several at once, and one is due every minute at most while
/// a light is missing.
pub const DISCOVERY_STUCK_AFTER: Duration = Duration::from_secs(180);
/// How long the kernel may take to close a light's connection. Normally 4 s, at
/// the very most 32 s; while it lasts, no reconnect to that light can succeed.
pub const CLOSING_AFTER: Duration = Duration::from_secs(120);
/// How soon to ask recovery again when it does not say.
const ASK_AGAIN: Duration = Duration::from_secs(15);

/// What the service status line should say about the controller.
#[derive(Debug, Default)]
pub struct Health {
    /// Stalled or deaf: no light is being reached.
    pub stalled: AtomicBool,
    /// Connected lights work, missing ones cannot come back.
    pub discovery_stuck: AtomicBool,
}

/// Everything the checks go by, at one moment. The running counts are only good
/// for telling whether they moved.
#[derive(Debug, Clone)]
pub struct Reading {
    pub at: Instant,
    pub counters: Counters,
    /// Writes to lights the platform has accepted.
    pub writes: u64,
    /// Scans the platform has accepted, and how long they ran in total.
    pub scans: u64,
    pub scanned: Duration,
    /// Advertising reports heard; `None` while they cannot be counted.
    pub adverts: Option<u64>,
    /// Lights with a live session.
    pub sessions: usize,
    /// The kernel's connections and when they were read, if lately.
    pub links: Option<(Instant, Vec<KernelConn>)>,
    /// When each configured light was last heard advertising.
    pub heard: HashMap<[u8; 6], Instant>,
}

/// Where readings come from: the machine, or a test.
pub trait Source: Send + Sync + 'static {
    /// `Ok(None)`: the adapter is not there.
    fn read(&self) -> std::io::Result<Option<Reading>>;
}

/// The running bridge's readings.
pub struct Machine {
    pub index: u16,
    pub scan: Arc<ScanCoordinator>,
    pub adverts: Arc<Adverts>,
    pub heard: Arc<Heard>,
    pub links: Arc<KernelLinks>,
    /// The configured lights.
    pub lights: Vec<[u8; 6]>,
}

impl Source for Machine {
    fn read(&self) -> std::io::Result<Option<Reading>> {
        let Some(counters) = hci::counters(self.index)? else { return Ok(None) };
        let at = clock::now();
        Ok(Some(Reading {
            at,
            counters,
            writes: ble::writes_accepted(),
            scans: ble::discovery_starts(),
            scanned: self.scan.scanned(at),
            adverts: self.adverts.count(),
            sessions: self.scan.connected(),
            links: self.links.list(at),
            heard: self.lights.iter().filter_map(|&mac| Some((mac, self.heard.last(mac)?))).collect(),
        }))
    }
}

/// One way the controller can fail.
trait Check: Send {
    fn problem(&self) -> Problem;

    /// Take a reading in. `Some(since)` for as long as something is wrong and
    /// has been for long enough to act on.
    fn observe(&mut self, r: &Reading) -> Option<Instant>;

    /// Start over from the next reading.
    fn forget(&mut self);

    /// What decides, around a reset, whether it is still wrong. `r` is the
    /// reading that led to it.
    fn judge(&self, r: &Reading) -> Judge;

    /// What to log: when it goes wrong, when it is right again, and when no
    /// reset has helped.
    fn words(&self) -> [&'static str; 3];
}

/// Whether it is still wrong, given when in the reset that is asked.
type StillBad = dyn FnMut(recovery::Check, &Reading) -> bool + Send;

/// See [`Check::judge`].
struct Judge {
    still_bad: Box<StillBad>,
    /// It goes by the kernel's connections, so it needs a list read after the
    /// question was asked.
    by_links: bool,
}

impl Judge {
    fn new(still_bad: impl FnMut(recovery::Check, &Reading) -> bool + Send + 'static) -> Self {
        Self { still_bad: Box::new(still_bad), by_links: false }
    }
}

/// Writes are accepted, and not one packet leaves the adapter.
///
/// BlueZ answers a write as soon as it has queued it, so that a write was
/// accepted says nothing. The kernel's count of packets sent does: it stops the
/// moment the controller stops taking them, for every light at once.
#[derive(Debug, Default)]
struct Stalled {
    last: Option<(Counters, Option<u64>)>,
    /// The write count when a packet last left.
    sent: u64,
    /// Since when a write has been waiting, and the write count then. It takes
    /// a later one too: the two counts are not read at the same instant, and
    /// one write can lose a race with its link going down.
    waiting: Option<(Instant, u64)>,
    since: Option<Instant>,
}

impl Check for Stalled {
    fn problem(&self) -> Problem {
        Problem::ControllerStalled
    }

    fn observe(&mut self, r: &Reading) -> Option<Instant> {
        // No light gets a session without a packet to it, so this driver does
        // not count them.
        if r.counters.acl_tx == 0 {
            return None;
        }
        let Some((last, adverts)) = self.last.replace((r.counters, r.adverts)) else {
            self.sent = r.writes;
            return None;
        };
        if r.counters.acl_tx != last.acl_tx {
            self.sent = r.writes;
            self.waiting = None;
        }
        // Once reported, only data from a light ends it. Packets going out do
        // not: a controller that was reset takes a few and may still pass
        // nothing on. With no light left to hear from, one that hears
        // advertisements gets the benefit of the doubt.
        if self.since.is_some() {
            let hears = r.sessions == 0 && r.adverts.is_some() && r.adverts != adverts;
            if r.counters.acl_rx != last.acl_rx || hears {
                self.since = None;
            }
            return self.since;
        }
        if r.sessions == 0 {
            self.sent = r.writes;
            self.waiting = None;
            return None;
        }
        if r.writes <= self.sent {
            return None;
        }
        let (since, first) = *self.waiting.get_or_insert((r.at, r.writes));
        if r.at.saturating_duration_since(since) >= STALLED_AFTER && r.writes > first {
            self.since = Some(since);
        }
        self.since
    }

    fn forget(&mut self) {
        *self = Self::default();
    }

    fn judge(&self, r: &Reading) -> Judge {
        let before = r.counters.acl_rx;
        Judge::new(move |_, now| now.counters.acl_rx == before)
    }

    fn words(&self) -> [&'static str; 3] {
        [
            "the Bluetooth controller has stopped passing traffic: writes are accepted but no packet \
             leaves the adapter, so no light is being reached, whatever the platform says",
            "the Bluetooth controller is passing traffic again",
            "no data has come back from any light after a reset: the controller is still stalled, or no \
             light is in reach",
        ]
    }
}

/// Nothing is heard from any device while the bridge scans and no light is
/// connected.
///
/// Such a controller answers every command, so scans start fine and find
/// nobody. How much silence is suspicious depends on the place: with neighbours
/// all around there is none, and with one weak light and nobody else a scan
/// often hears nothing. So it is measured against the silences that ended by
/// themselves.
#[derive(Debug, Default)]
struct Deaf {
    last: Option<u64>,
    /// Whether anything was connected.
    linked: bool,
    /// Since when it has been silent, and the scan time then.
    silent: Option<(Instant, Duration)>,
    since: Option<Instant>,
    /// The longest silence, in scan time, that ended without a reset.
    normal: Duration,
}

impl Deaf {
    /// Whether the kernel holds a link to anything.
    fn linked(r: &Reading) -> bool {
        r.links.as_ref().is_some_and(|(_, conns)| links::any_up(conns))
    }

    /// How much scanning has to hear nothing before it means something.
    fn enough(&self) -> Duration {
        self.normal.saturating_mul(DEAF_FACTOR).clamp(DEAF_SCANNED, DEAF_SCANNED_MOST)
    }
}

impl Check for Deaf {
    fn problem(&self) -> Problem {
        Problem::ControllerDeaf
    }

    fn observe(&mut self, r: &Reading) -> Option<Instant> {
        let Some(adverts) = r.adverts else {
            self.forget();
            return None;
        };
        if self.last.replace(adverts).is_some_and(|last| last != adverts) {
            if let Some((_, scanned)) = self.silent.take() {
                self.normal = self.normal.max(r.scanned.saturating_sub(scanned));
            }
            self.since = None;
            return None;
        }
        // Once reported, only an advertisement ends it: a session can be a
        // stale record, and a light that is really back was heard first.
        if self.since.is_some() {
            return self.since;
        }
        let linked = Self::linked(r);
        // A link that comes or goes is the controller's doing.
        let relinked = std::mem::replace(&mut self.linked, linked) != linked;
        if r.sessions > 0 || relinked {
            self.silent = None;
            return None;
        }
        let (since, scanned) = *self.silent.get_or_insert((r.at, r.scanned));
        let after = if linked { DEAF_AFTER_LINKED } else { DEAF_AFTER };
        if r.at.saturating_duration_since(since) >= after && r.scanned.saturating_sub(scanned) >= self.enough() {
            self.since = Some(since);
        }
        self.since
    }

    fn forget(&mut self) {
        *self = Self { normal: self.normal, ..Self::default() };
    }

    fn judge(&self, r: &Reading) -> Judge {
        let (before, linked) = (r.adverts, Self::linked(r));
        Judge::new(move |check, now| {
            // A link that was there all along proves nothing until the reset
            // has cut it.
            let proof = Self::linked(now) && !(linked && check == recovery::Check::Before);
            now.adverts == before && now.sessions == 0 && !proof
        })
    }

    fn words(&self) -> [&'static str; 3] {
        [
            "the Bluetooth controller has stopped hearing: it scans, no light is connected, and no \
             advertisement from any device comes in, so no light can be found or reconnected",
            "the Bluetooth controller hears again",
            "the Bluetooth controller still hears nothing after a reset: it is still deaf, or every light is \
             off and nothing else nearby transmits",
        ]
    }
}

/// Scans are accepted, and not one command reaches the controller.
///
/// The kernel's discovery can get stuck half stopped. BlueZ then goes on
/// answering scan requests with success, and the kernel no longer looks for the
/// lights it has been asked to connect to. Connected ones are unaffected.
#[derive(Debug, Default)]
struct DiscoveryStuck {
    last: Option<u32>,
    /// The scan count when a command last went out.
    answered: u64,
    /// Since when a scan has gone unanswered, and the scan count then. It takes
    /// two more, for the same reason as [`Stalled::waiting`].
    waiting: Option<(Instant, u64)>,
    since: Option<Instant>,
}

impl Check for DiscoveryStuck {
    fn problem(&self) -> Problem {
        Problem::DiscoveryStuck
    }

    fn observe(&mut self, r: &Reading) -> Option<Instant> {
        // No adapter comes up without a command, so this driver does not count
        // them.
        if r.counters.cmd_tx == 0 {
            return None;
        }
        let moved = self.last.replace(r.counters.cmd_tx) != Some(r.counters.cmd_tx);
        if moved {
            *self = Self { last: self.last, answered: r.scans, ..Self::default() };
            return None;
        }
        if self.since.is_some() || r.scans <= self.answered {
            return self.since;
        }
        let (since, first) = *self.waiting.get_or_insert((r.at, r.scans));
        if r.at.saturating_duration_since(since) >= DISCOVERY_STUCK_AFTER && r.scans >= first + 2 {
            self.since = Some(since);
        }
        self.since
    }

    fn forget(&mut self) {
        *self = Self::default();
    }

    /// Before a reset, any command since proves it works. After one that proves
    /// nothing, because the reset sends dozens itself: the first look is only a
    /// baseline, and from there on it takes a scan followed by a command. A
    /// light coming back proves it either way.
    fn judge(&self, r: &Reading) -> Judge {
        let (cmd_tx, sessions) = (r.counters.cmd_tx, r.sessions);
        let mut baseline: Option<(u32, u64)> = None;
        Judge::new(move |when, now| {
            let seen = (now.counters.cmd_tx, now.scans);
            if now.sessions > sessions {
                return false;
            }
            match (when, baseline) {
                (recovery::Check::Before, _) => seen.0 == cmd_tx,
                (recovery::Check::After { first: false, .. }, Some((cmd_tx, scans))) => {
                    !(seen.1 > scans && seen.0 != cmd_tx)
                }
                (recovery::Check::After { .. }, _) => {
                    baseline = Some(seen);
                    true
                }
            }
        })
    }

    fn words(&self) -> [&'static str; 3] {
        [
            "Bluetooth discovery is stuck: scans are accepted but not one command reaches the controller, so \
             no missing light can be found or reconnect (connected ones are unaffected)",
            "Bluetooth discovery works again",
            "Bluetooth discovery is still stuck after a reset, so missing lights cannot reconnect",
        ]
    }
}

/// The kernel has been closing a light's connection for minutes.
///
/// It waits for the controller to confirm, and if that never comes, for ever. A
/// new connect to the light then joins the dying connection and never
/// completes. Only for a light heard advertising since: one that is off is in
/// nobody's way.
#[derive(Debug, Default)]
struct Closing {
    /// Since when, by the readings' own time.
    since: HashMap<[u8; 6], Instant>,
    read_at: Option<Instant>,
}

impl Closing {
    /// The lights it has gone on too long for, and since when.
    fn stuck<'a>(&'a self, r: &'a Reading) -> impl Iterator<Item = ([u8; 6], Instant)> + 'a {
        self.since.iter().map(|(&mac, &since)| (mac, since)).filter(|(mac, since)| {
            self.read_at.is_some_and(|t| t.saturating_duration_since(*since) >= CLOSING_AFTER)
                && r.heard.get(mac).is_some_and(|heard| heard >= since)
        })
    }
}

impl Check for Closing {
    fn problem(&self) -> Problem {
        Problem::KernelStuck
    }

    fn observe(&mut self, r: &Reading) -> Option<Instant> {
        if let Some((at, conns)) = r.links.as_ref().filter(|(at, _)| self.read_at.is_none_or(|t| *at > t)) {
            self.read_at = Some(*at);
            let closing: Vec<[u8; 6]> =
                conns.iter().map(|c| c.addr).filter(|&mac| links::is_closing(conns, mac)).collect();
            self.since.retain(|mac, _| closing.contains(mac));
            for mac in closing {
                self.since.entry(mac).or_insert(*at);
            }
        }
        self.stuck(r).map(|(_, since)| since).min()
    }

    fn forget(&mut self) {
        *self = Self::default();
    }

    fn judge(&self, r: &Reading) -> Judge {
        let stuck: Vec<[u8; 6]> = self.stuck(r).map(|(mac, _)| mac).collect();
        let still_bad = move |_, now: &Reading| {
            now.links.as_ref().is_some_and(|(_, conns)| stuck.iter().any(|&mac| links::is_closing(conns, mac)))
        };
        Judge { by_links: true, ..Judge::new(still_bad) }
    }

    fn words(&self) -> [&'static str; 3] {
        [
            "the kernel cannot finish closing the connection to a light that is there and advertising, so no \
             reconnect to it can succeed",
            "no light's connection is stuck closing any more",
            "a light's connection is still stuck closing after a reset, so it cannot reconnect",
        ]
    }
}

/// One check, and where it stands.
struct Watched {
    check: Box<dyn Check>,
    /// Since when it has been wrong.
    bad: Option<Instant>,
    /// Do not ask for a reset before this.
    ask_at: Option<Instant>,
    said: Repeats,
}

impl Watched {
    fn new(check: impl Check + 'static) -> Self {
        Self { check: Box::new(check), bad: None, ask_at: None, said: Repeats::default() }
    }

    fn is_bad(&self) -> bool {
        self.bad.is_some()
    }

    fn start_over(&mut self) {
        self.check.forget();
        self.bad = None;
        self.ask_at = None;
        self.said.clear();
    }

    /// Take a reading in, and say what changed.
    fn take(&mut self, adapter: &str, r: &Reading) {
        let [wrong, right, _] = self.check.words();
        let was = std::mem::replace(&mut self.bad, self.check.observe(r));
        match (was, self.bad) {
            (None, Some(since)) => error!(
                adapter = %adapter, for_secs = r.at.saturating_duration_since(since).as_secs(),
                lights_connected = r.sessions, acl_tx = r.counters.acl_tx, acl_rx = r.counters.acl_rx,
                commands = r.counters.cmd_tx, scans = r.scans, adverts = ?r.adverts,
                inquiry = r.counters.inquiry, "{wrong}"
            ),
            (Some(since), None) => {
                info!(adapter = %adapter, after_secs = r.at.saturating_duration_since(since).as_secs(), "{right}");
                self.ask_at = None;
                self.said.clear();
            }
            _ => {}
        }
    }

    /// Whether to ask for a reset now, and since when it has been wrong.
    fn wants_reset(&self, now: Instant) -> Option<Instant> {
        self.bad.filter(|_| self.ask_at.is_none_or(|t| now >= t))
    }

    /// Recovery has answered.
    fn answered(&mut self, adapter: &str, outcome: Outcome) {
        let [_, right, helpless] = self.check.words();
        let now = clock::now();
        match outcome {
            Outcome::AlreadyClear => {
                info!(adapter = %adapter, "{right} (nothing had to be reset)");
                self.start_over();
            }
            Outcome::Cleared(step) => {
                info!(adapter = %adapter, step = %step, "{right}");
                self.start_over();
            }
            Outcome::StillBad | Outcome::CouldNotRun => {
                self.ask_at = Some(now + ASK_AGAIN);
                if self.said.due("helpless", now).is_some() {
                    error!(
                        adapter = %adapter,
                        "{helpless}. The bridge will try again later; check `dmesg`, and replug the \
                         adapter if this persists"
                    );
                }
            }
            Outcome::NotDue(wait) => {
                self.ask_at = Some(now + wait.min(recovery::ASK_WITHIN));
                if self.said.due("wait", now).is_some() {
                    info!(adapter = %adapter, wait_secs = wait.as_secs(), "the next reset is not due yet");
                }
            }
            Outcome::Disabled => {
                self.ask_at = Some(now + Repeats::EVERY);
                warn!(
                    adapter = %adapter,
                    "stale_link_recovery = \"off\", so the adapter is left alone. By hand: `btmgmt power \
                     off`, `btmgmt power on`, `systemctl restart bluetooth`"
                );
            }
        }
    }
}

/// The reset one of the checks has asked for.
type Asking = (usize, BoxFuture<'static, Outcome>);

/// Ask recovery to clear what `check` found, `since` when.
fn ask<S: Source>(
    check: &dyn Check,
    since: Instant,
    r: &Reading,
    source: &Arc<S>,
    recovery: &Arc<Recovery>,
) -> BoxFuture<'static, Outcome> {
    let request = Request { problem: check.problem(), subject: "controller", since };
    let judge = Arc::new(tokio::sync::Mutex::new(check.judge(r)));
    let (source, recovery) = (source.clone(), recovery.clone());
    Box::pin(async move {
        recovery
            .recover(request, |when| {
                let (source, judge) = (source.clone(), judge.clone());
                async move { still_bad(&*source, &mut *judge.lock().await, when).await }
            })
            .await
    })
}

/// Put the question to `judge`, with a reading taken now. A reset needs proof,
/// and so does a cure: while there is nothing to read the answer is "no" before
/// a reset, and "still" after it.
async fn still_bad(source: &impl Source, judge: &mut Judge, when: recovery::Check) -> bool {
    let unknown = when != recovery::Check::Before;
    let asked = clock::now();
    loop {
        let Ok(Some(r)) = source.read() else { return unknown };
        if !judge.by_links || r.links.as_ref().is_some_and(|(at, _)| *at >= asked) {
            return (judge.still_bad)(when, &r);
        }
        // The connection list is read every few seconds: wait for the next one.
        if r.links.is_none() || r.at.saturating_duration_since(asked) >= FRESH_READING_WAIT {
            return unknown;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Watch the controller for as long as the bridge runs. Never returns.
pub async fn watch<S: Source>(adapter: &str, source: Arc<S>, recovery: Arc<Recovery>, health: Arc<Health>) {
    const STALLED: usize = 0;
    const DEAF: usize = 1;
    const DISCOVERY: usize = 2;
    let mut checks = [
        Watched::new(Stalled::default()),
        Watched::new(Deaf::default()),
        Watched::new(DiscoveryStuck::default()),
        Watched::new(Closing::default()),
    ];
    let mut asking: Option<Asking> = None;
    let mut unreadable = false;
    let mut tick = interval(CHECK_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let reading = match source.read() {
                    Ok(reading) => {
                        if std::mem::take(&mut unreadable) {
                            info!(adapter = %adapter, "the adapter's packet counters can be read again");
                        }
                        reading
                    }
                    Err(e) => {
                        if !std::mem::replace(&mut unreadable, true) {
                            warn!(
                                adapter = %adapter, error = %e,
                                "cannot read the adapter's packet counters: a controller that fails will not \
                                 be noticed until this clears"
                            );
                        }
                        None
                    }
                };
                // While a reset for one is running, what that one sees is the
                // reset. The others keep watching.
                let busy = asking.as_ref().map(|(i, _)| *i);
                match reading {
                    // With no adapter there is nothing to judge. The presence
                    // check (`bridge.rs`) deals with that.
                    None => checks.iter_mut().for_each(Watched::start_over),
                    Some(r) => {
                        trace!(adapter = %adapter, reading = ?r, "controller reading");
                        for (_, c) in checks.iter_mut().enumerate().filter(|(i, _)| Some(*i) != busy) {
                            c.take(adapter, &r);
                        }
                        if busy.is_none() {
                            let first = checks.iter().enumerate().find_map(|(i, c)| Some((i, c.wants_reset(r.at)?)));
                            asking = first.map(|(i, since)| (i, ask(&*checks[i].check, since, &r, &source, &recovery)));
                        }
                    }
                }
            }
            outcome = answer(&mut asking) => {
                if let Some((i, _)) = asking.take() {
                    debug!(adapter = %adapter, problem = %checks[i].check.problem(), outcome = ?outcome, "recovery answered");
                    checks[i].answered(adapter, outcome);
                }
            }
        }
        health.stalled.store(checks[STALLED].is_bad() || checks[DEAF].is_bad(), Ordering::Relaxed);
        health.discovery_stuck.store(checks[DISCOVERY].is_bad(), Ordering::Relaxed);
    }
}

/// The answer to the reset asked for; waits for ever while there is none.
async fn answer(asking: &mut Option<Asking>) -> Outcome {
    match asking {
        Some((_, outcome)) => outcome.await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::{RecoveryMode, Step};
    use std::sync::Mutex;

    const SEC: Duration = Duration::from_secs(1);
    const LIGHT: [u8; 6] = [0xF2, 0x43, 0xCF, 0xE2, 0x23, 0xD2];
    const OTHER: [u8; 6] = [0xD6, 0x50, 0xF2, 0xF6, 0xBB, 0x1B];
    const CYCLED: recovery::Check = recovery::Check::After { step: Step::CycleAdapter, first: true };
    const LATER: recovery::Check = recovery::Check::After { step: Step::CycleAdapter, first: false };

    /// A quiet adapter with nothing connected, at `at`.
    fn quiet(at: Instant) -> Reading {
        Reading {
            at,
            counters: Counters { acl_tx: 100, acl_rx: 50, cmd_tx: 1000, inquiry: false },
            writes: 0,
            scans: 0,
            scanned: Duration::ZERO,
            adverts: Some(7),
            sessions: 0,
            links: None,
            heard: HashMap::new(),
        }
    }

    fn conn(addr: [u8; 6], state: u16) -> KernelConn {
        KernelConn { addr, handle: 1, state }
    }

    /// Feed a check one reading every 5 s from second 0, each made by `make`
    /// from the second and a quiet reading. Returns the first second it was
    /// wrong at, and since when.
    fn first_bad(check: &mut impl Check, secs: u64, make: impl Fn(u64, Reading) -> Reading) -> Option<(u64, u64)> {
        let t0 = Instant::now();
        for s in (0..secs).step_by(5) {
            if let Some(since) = check.observe(&make(s, quiet(t0 + s as u32 * SEC))) {
                return Some((s, (since - t0).as_secs()));
            }
        }
        None
    }

    // ---- stalled ----

    /// Three lights connected, a write every 5 s, and packets that follow for
    /// as long as `passes` says.
    fn busy(s: u64, r: Reading, passes_until: u64) -> Reading {
        let moved = s.min(passes_until) as u32;
        Reading {
            writes: s,
            sessions: 3,
            counters: Counters { acl_tx: 100 + moved, acl_rx: 50 + moved, ..r.counters },
            ..r
        }
    }

    #[test]
    fn a_working_controller_never_reads_as_stalled() {
        assert_eq!(first_bad(&mut Stalled::default(), 100_000, |s, r| busy(s, r, u64::MAX)), None);
        // A flat count with nothing asked of it: a long probe interval over a
        // scene that does not change.
        let idle = |_, r: Reading| Reading { writes: 42, sessions: 3, ..r };
        assert_eq!(first_bad(&mut Stalled::default(), 100_000, idle), None);
        // Nothing connected: nothing to judge.
        let nobody = |s, r: Reading| Reading { sessions: 0, ..busy(s, r, 0) };
        assert_eq!(first_bad(&mut Stalled::default(), 100_000, nobody), None);
    }

    #[test]
    fn a_driver_that_counts_nothing_it_sends_shows_no_fault() {
        let blind = |s, r| {
            let r = busy(s, bursts(s, r, 0), u64::MAX);
            Reading { counters: Counters { acl_tx: 0, cmd_tx: 0, ..r.counters }, ..r }
        };
        assert_eq!(first_bad(&mut Stalled::default(), 100_000, blind), None);
        assert_eq!(first_bad(&mut DiscoveryStuck::default(), 100_000, blind), None);
    }

    #[test]
    fn a_stall_is_found_at_the_limit_and_not_before() {
        // Packets stop at 600 s; the first write to go nowhere is seen at 605.
        let mut c = Stalled::default();
        assert_eq!(first_bad(&mut c, 10_000, |s, r| busy(s, r, 600)), Some((605 + 90, 605)));
    }

    #[test]
    fn one_unsent_write_is_not_a_stall() {
        // The counts are read a moment apart, so one write can be ahead.
        let one = |s: u64, r: Reading| Reading { writes: u64::from(s >= 5), sessions: 1, ..r };
        assert_eq!(first_bad(&mut Stalled::default(), 5_000, one), None);
        let two = |s: u64, r: Reading| Reading { writes: u64::from(s >= 5) + u64::from(s >= 1000), sessions: 1, ..r };
        assert_eq!(first_bad(&mut Stalled::default(), 5_000, two), Some((1000, 5)));
    }

    #[test]
    fn only_data_from_a_light_ends_a_stall() {
        let t0 = Instant::now();
        let mut c = Stalled::default();
        assert!(first_bad(&mut c, 500, |s, r| busy(s, r, 0)).is_some());
        let mut now = busy(1000, quiet(t0 + 1000 * SEC), 0);
        // Packets go out again, or every light drops: a reset does both.
        now.counters.acl_tx += 30;
        assert!(c.observe(&now).is_some());
        now.sessions = 0;
        assert!(c.observe(&now).is_some());
        now.counters.acl_rx += 1;
        assert!(c.observe(&now).is_none());
        // With no light left to send any, hearing advertisements will do.
        assert!(first_bad(&mut c, 500, |s, r| busy(s, r, 0)).is_some());
        now = busy(1000, quiet(t0 + 1000 * SEC), 0);
        now.sessions = 0;
        assert!(c.observe(&now).is_some());
        now.adverts = Some(8);
        assert!(c.observe(&now).is_none());
    }

    #[test]
    fn a_stall_is_cured_when_data_comes_back() {
        let r = busy(100, quiet(Instant::now()), 0);
        let mut judge = Stalled::default().judge(&r);
        let mut now = r.clone();
        now.counters.acl_tx += 9;
        assert!((judge.still_bad)(CYCLED, &now), "packets going out prove nothing");
        now.counters.acl_rx += 1;
        assert!(!(judge.still_bad)(LATER, &now));
    }

    // ---- deaf ----

    /// Scanning 8 s in every 23, hearing nobody.
    fn scanning(s: u64, r: Reading) -> Reading {
        Reading { scanned: ((s / 23) * 8 + (s % 23).min(8)) as u32 * SEC, ..r }
    }

    #[test]
    fn a_controller_that_hears_nobody_is_deaf_within_a_minute() {
        assert_eq!(first_bad(&mut Deaf::default(), 1000, scanning), Some((60, 0)));
        // Three lights connected until they all drop at 5000 s.
        let dropped = |s: u64, r| Reading { sessions: if s < 5000 { 3 } else { 0 }, ..scanning(s, r) };
        assert_eq!(first_bad(&mut Deaf::default(), 10_000, dropped), Some((5060, 5000)));
    }

    #[test]
    fn silence_means_nothing_unless_somebody_listened() {
        // Nothing scans: no light is configured, or all of them are parked.
        assert_eq!(first_bad(&mut Deaf::default(), 100_000, |_, r| r), None);
        // One burst is not enough, however long ago.
        let one = |s: u64, r| Reading { scanned: s.min(8) as u32 * SEC, ..r };
        assert_eq!(first_bad(&mut Deaf::default(), 100_000, one), None);
        // Nobody counts the reports: a count that stands still proves nothing.
        let uncounted = |s, r| Reading { adverts: None, ..scanning(s, r) };
        assert_eq!(first_bad(&mut Deaf::default(), 100_000, uncounted), None);
    }

    /// One weak light and nobody else around: a burst often hears nothing, and
    /// the controller is fine. `every` seconds from burst to burst.
    #[tokio::test(start_paused = true)]
    async fn silence_is_measured_against_what_is_normal_here() {
        // A fixed pattern that looks random: one burst in three is silent.
        let hears = |burst: u64| !(burst.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40).is_multiple_of(3);
        for every in [23, 68] {
            let (resets, _) = watched(86_400, 0, move |s, r, _| {
                let heard = (0..=s / every).filter(|b| hears(*b)).count() as u64;
                Reading { scanned: ((s / every) * 8 + (s % every).min(8)) as u32 * SEC, adverts: Some(heard), ..r }
            })
            .await;
            assert!(resets.len() <= 4, "{} resets in a day, a burst every {every} s: {resets:?}", resets.len());
        }
        // It still gets there when that controller fails for good.
        let mut c = Deaf::default();
        let quiet_place = |s: u64, r| Reading { adverts: Some(if s < 4000 { s / 50 } else { 80 }), ..scanning(s, r) };
        let (found, _) = first_bad(&mut c, 10_000, quiet_place).expect("deaf in the end");
        assert!((4060..=4240).contains(&found), "after {} s", found - 4000);
    }

    #[test]
    fn a_controller_that_something_is_connected_through_is_not_taken_for_deaf_so_soon() {
        let sessions = |s, r| Reading { sessions: 1, ..scanning(s, r) };
        assert_eq!(first_bad(&mut Deaf::default(), 100_000, sessions), None);
        // Every light is off, and a keyboard is connected through the adapter.
        let with = |s, r: Reading, state| Reading { links: Some((r.at, vec![conn(OTHER, state)])), ..scanning(s, r) };
        let keyboard = |s, r| with(s, r, 1);
        assert_eq!(first_bad(&mut Deaf::default(), 100_000, keyboard), Some((605, 5)));
        // It drops for half a minute now and then, and comes back.
        let on_and_off = |s, r| with(s, r, if s % 300 < 30 { 8 } else { 1 });
        assert_eq!(first_bad(&mut Deaf::default(), 100_000, on_and_off), None);
        // A connection that only half exists proves nothing.
        let dying = |s, r: Reading| Reading { links: Some((r.at, vec![conn(OTHER, 8)])), ..scanning(s, r) };
        assert_eq!(first_bad(&mut Deaf::default(), 1000, dying), Some((60, 0)));
        // One report now and then is enough to clear it.
        let neighbour = |s: u64, r| Reading { adverts: Some(s / 50), ..scanning(s, r) };
        assert_eq!(first_bad(&mut Deaf::default(), 100_000, neighbour), None);
    }

    #[test]
    fn only_an_advertisement_ends_deafness() {
        let t0 = Instant::now();
        let mut c = Deaf::default();
        assert!(first_bad(&mut c, 1000, scanning).is_some());
        let session = Reading { sessions: 1, ..quiet(t0 + 1000 * SEC) };
        assert!(c.observe(&session).is_some(), "a session can be a stale record");
        assert!(c.observe(&Reading { adverts: Some(8), ..session }).is_none());
        // For a reset, a light that is back will do.
        let r = quiet(t0);
        let mut judge = Deaf::default().judge(&r);
        assert!((judge.still_bad)(CYCLED, &r));
        assert!(!(judge.still_bad)(LATER, &Reading { sessions: 1, ..r.clone() }));
        assert!(!(judge.still_bad)(LATER, &Reading { adverts: Some(8), ..r.clone() }));
        // So will any other link, but not one from before the reset.
        let linked = Reading { links: Some((t0, vec![conn(OTHER, 1)])), ..r.clone() };
        assert!(!(judge.still_bad)(recovery::Check::Before, &linked));
        let mut judge = Deaf::default().judge(&linked);
        assert!((judge.still_bad)(recovery::Check::Before, &linked));
        assert!((judge.still_bad)(CYCLED, &r));
        assert!(!(judge.still_bad)(LATER, &linked));
    }

    // ---- stuck discovery ----

    /// A burst accepted every 25 s, each sending commands until `until`.
    fn bursts(s: u64, r: Reading, until: u64) -> Reading {
        let answered = (s.min(until) / 25) as u32;
        Reading { scans: s / 25, counters: Counters { cmd_tx: 1000 + 6 * answered, ..r.counters }, ..r }
    }

    #[test]
    fn a_stack_that_answers_its_scans_is_not_stuck() {
        assert_eq!(first_bad(&mut DiscoveryStuck::default(), 100_000, |s, r| bursts(s, r, u64::MAX)), None);
        // No scan asked for, no command sent: every light is connected.
        assert_eq!(first_bad(&mut DiscoveryStuck::default(), 100_000, |_, r| r), None);
        // One or two more scans than commands: read a moment apart.
        for ahead in [1, 2] {
            let few = |s: u64, r| Reading { scans: (s / 5).min(ahead), ..r };
            assert_eq!(first_bad(&mut DiscoveryStuck::default(), 10_000, few), None, "{ahead}");
        }
    }

    #[test]
    fn a_stuck_discovery_is_found_at_the_limit_and_not_before() {
        let mut c = DiscoveryStuck::default();
        // The last command goes out at 500 s; the scan at 525 is the first
        // to get no answer.
        assert_eq!(first_bad(&mut c, 10_000, |s, r| bursts(s, r, 500)), Some((525 + 180, 525)));
        let t0 = Instant::now();
        assert!(c.observe(&bursts(5000, quiet(t0), 500)).is_some());
        assert!(c.observe(&bursts(5000, quiet(t0), 525)).is_none(), "one command ends it");
    }

    #[test]
    fn a_resets_own_commands_do_not_prove_discovery_works() {
        let at = |cmd_tx, scans, sessions| {
            let r = quiet(Instant::now());
            Reading { counters: Counters { cmd_tx, ..r.counters }, scans, sessions, ..r }
        };
        let judge = || DiscoveryStuck::default().judge(&at(1000, 40, 2));
        // Before anything ran: a command since, or a light back, means it works.
        assert!((judge().still_bad)(recovery::Check::Before, &at(1000, 41, 2)));
        assert!(!(judge().still_bad)(recovery::Check::Before, &at(1001, 41, 2)));
        assert!(!(judge().still_bad)(recovery::Check::Before, &at(1000, 41, 3)));
        // The reset sent 49 and dropped the lights: only a baseline. More
        // commands without a scan, or scans without commands: still stuck.
        let mut j = judge();
        assert!((j.still_bad)(CYCLED, &at(1049, 41, 0)));
        assert!((j.still_bad)(LATER, &at(1055, 41, 1)));
        assert!((j.still_bad)(LATER, &at(1049, 43, 2)));
        assert!(!(j.still_bad)(LATER, &at(1055, 43, 2)));
        // The next step starts from a baseline of its own.
        let restarted = recovery::Check::After { step: Step::RestartDaemon, first: true };
        assert!((j.still_bad)(restarted, &at(1100, 50, 0)));
        assert!((j.still_bad)(LATER, &at(1100, 52, 1)));
        // And a missing light coming back settles it.
        assert!(!(j.still_bad)(LATER, &at(1100, 52, 3)));
    }

    // ---- stuck closing ----

    /// The light's connection closing from 100 s on, the light advertising
    /// again from `heard_from` on.
    fn closing(s: u64, r: Reading, heard_from: u64) -> Reading {
        let state = if s < 100 { 1 } else { 8 };
        let heard = if s >= heard_from { [(LIGHT, r.at)].into() } else { HashMap::new() };
        Reading { links: Some((r.at, vec![conn(LIGHT, state), conn(OTHER, 1)])), heard, ..r }
    }

    #[test]
    fn a_connection_that_never_closes_is_found_at_the_limit() {
        assert_eq!(first_bad(&mut Closing::default(), 10_000, |s, r| closing(s, r, 120)), Some((220, 100)));
        // Only once the light is heard again. One that is off is never found.
        assert_eq!(first_bad(&mut Closing::default(), 10_000, |s, r| closing(s, r, 3000)), Some((3000, 100)));
        assert_eq!(first_bad(&mut Closing::default(), 100_000, |s, r| closing(s, r, u64::MAX)), None);
    }

    #[test]
    fn a_connection_that_closes_or_works_is_not_stuck() {
        // Closing for 90 s in every 120, over and over.
        let normal = |s: u64, r: Reading| closing(if s % 120 < 90 { 100 } else { 0 }, r, 0);
        assert_eq!(first_bad(&mut Closing::default(), 100_000, normal), None);
        // A new connection next to the dying one works.
        let both = |_, r: Reading| Reading { links: Some((r.at, vec![conn(LIGHT, 8), conn(LIGHT, 1)])), ..closing(100, r, 0) };
        assert_eq!(first_bad(&mut Closing::default(), 10_000, both), None);
        // The same old list over and over is one reading.
        let t0 = Instant::now();
        let old = move |_, r: Reading| Reading { links: Some((t0, vec![conn(LIGHT, 8)])), ..closing(100, r, 0) };
        assert_eq!(first_bad(&mut Closing::default(), 10_000, old), None);
    }

    #[test]
    fn a_cure_is_judged_by_the_lights_that_were_stuck() {
        let mut c = Closing::default();
        assert!(first_bad(&mut c, 1000, |s, r| closing(s, r, 0)).is_some());
        let r = closing(1000, quiet(Instant::now() + 1000 * SEC), 0);
        let mut judge = c.judge(&r);
        assert!(judge.by_links);
        assert!((judge.still_bad)(CYCLED, &r));
        // Another light that happens to be closing its link does not count.
        let other = Reading { links: Some((r.at, vec![conn(LIGHT, 1), conn(OTHER, 8)])), ..r };
        assert!(!(judge.still_bad)(CYCLED, &other));
    }

    // ---- the loop ----

    /// A machine whose readings a test scripts, second by second, from how many
    /// resets have run and when the last one did.
    struct Script<F> {
        began: Instant,
        resets: Arc<Mutex<Vec<Instant>>>,
        scan: Arc<ScanCoordinator>,
        make: F,
    }

    impl<F: Fn(u64, Reading, &[Instant]) -> Reading + Send + Sync + 'static> Source for Script<F> {
        fn read(&self) -> std::io::Result<Option<Reading>> {
            let now = clock::now();
            let r = Reading { sessions: self.scan.connected(), ..quiet(now) };
            Ok(Some((self.make)((now - self.began).as_secs(), r, &self.resets.lock().unwrap())))
        }
    }

    /// Run the loop over `make` for `secs`. Returns the second each power-cycle
    /// ran at (bluetoothd restarts are left out), and the health at the end.
    async fn watched(
        secs: u64,
        connected: usize,
        make: impl Fn(u64, Reading, &[Instant]) -> Reading + Send + Sync + 'static,
    ) -> (Vec<u64>, Arc<Health>) {
        let (scan, began) = (ScanCoordinator::new(), clock::now());
        let _sessions: Vec<_> = (0..connected).map(|_| scan.begin_session()).collect();
        let resets = Arc::new(Mutex::new(Vec::new()));
        let log = resets.clone();
        let recovery =
            Recovery::new(RecoveryMode::Auto, "hci0".into(), Default::default(), scan.clone(), Default::default())
                .carrying_out(move |step| {
                    if step == Step::CycleAdapter {
                        log.lock().unwrap().push(clock::now());
                    }
                    Ok(())
                });
        let source = Arc::new(Script { began, resets: resets.clone(), scan, make });
        let health = Arc::new(Health::default());
        let h = health.clone();
        let task = tokio::spawn(async move { watch("hci0", source, Arc::new(recovery), h).await });
        tokio::time::sleep(Duration::from_secs(secs)).await;
        task.abort();
        let at = resets.lock().unwrap().iter().map(|t| (*t - began).as_secs()).collect();
        (at, health)
    }

    #[tokio::test(start_paused = true)]
    async fn a_week_without_trouble_resets_nothing() {
        let (resets, health) = watched(7 * 86_400, 3, |s, r, _| busy(s, r, u64::MAX)).await;
        assert!(resets.is_empty(), "{resets:?}");
        assert!(!health.stalled.load(Ordering::Relaxed) && !health.discovery_stuck.load(Ordering::Relaxed));
    }

    #[tokio::test(start_paused = true)]
    async fn a_deaf_controller_is_reset_about_a_minute_after_the_lights_drop() {
        // Reset by reset: it hears again from the moment one has run.
        let (resets, health) = watched(5000, 0, |s, r, resets| {
            let r = scanning(s, r);
            match resets.last() {
                Some(_) => Reading { adverts: Some(s), ..r },
                None => r,
            }
        })
        .await;
        assert_eq!(resets, [60]);
        assert!(!health.stalled.load(Ordering::Relaxed), "and the status line is clean again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_place_with_nothing_to_hear_is_left_alone_more_and_more() {
        // Every light off, nobody else transmitting: a reset costs nothing and
        // helps nothing.
        let (resets, health) = watched(86_400, 0, |s, r, _| scanning(s, r)).await;
        assert!((3..=15).contains(&resets.len()), "{} resets in a day: {resets:?}", resets.len());
        assert!(health.stalled.load(Ordering::Relaxed));
        let gaps: Vec<u64> = resets.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.is_sorted(), "{gaps:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_fault_the_reset_only_clears_for_a_moment_does_not_loop() {
        // Discovery sticks again 30 s after every reset, and two lights that
        // work are dropped each time.
        let (resets, _) = watched(86_400, 2, |s, r, resets| {
            let sent: u32 = resets.iter().map(|at| 50 + (r.at - *at).as_secs().min(30) as u32).sum();
            Reading { scans: s / 25, counters: Counters { cmd_tx: 1000 + sent, ..r.counters }, ..r }
        })
        .await;
        assert!((2..=15).contains(&resets.len()), "{} resets in a day: {resets:?}", resets.len());
    }

    #[tokio::test(start_paused = true)]
    async fn the_other_checks_keep_watching_while_one_is_being_cured() {
        // Discovery is stuck from the start and no reset helps, which takes
        // three minutes to find out. Meanwhile, at 200 s, a connection starts
        // to close and never does; it has to be found at 200 + 120.
        let found = Arc::new(Mutex::new(None));
        let f = found.clone();
        let (scan, began) = (ScanCoordinator::new(), clock::now());
        let recovery = Arc::new(
            Recovery::new(RecoveryMode::Auto, "hci0".into(), Default::default(), scan.clone(), Default::default())
                .carrying_out(|_| Ok(())),
        );
        let script = Script {
            began,
            resets: Default::default(),
            scan,
            make: |s: u64, r: Reading, _: &[Instant]| closing(if s >= 200 { 100 } else { 0 }, bursts(s, r, 0), 0),
        };
        let mut checks = [Watched::new(DiscoveryStuck::default()), Watched::new(Closing::default())];
        let source = Arc::new(script);
        let mut asking: Option<Asking> = None;
        for _ in 0..200 {
            let r = source.read().unwrap().unwrap();
            let busy = asking.as_ref().map(|(i, _)| *i);
            for (i, c) in checks.iter_mut().enumerate() {
                if Some(i) != busy {
                    c.take("hci0", &r);
                }
            }
            if checks[1].is_bad() && f.lock().unwrap().is_none() {
                *f.lock().unwrap() = Some(((r.at - began).as_secs(), busy));
            }
            if busy.is_none() {
                if let Some(since) = checks[0].wants_reset(r.at) {
                    asking = Some((0, ask(&*checks[0].check, since, &r, &source, &recovery)));
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(5 * SEC) => {}
                outcome = answer(&mut asking) => {
                    asking = None;
                    checks[0].answered("hci0", outcome);
                }
            }
        }
        assert_eq!(*found.lock().unwrap(), Some((320, Some(0))), "found while the first was still being cured");
    }

    #[tokio::test(start_paused = true)]
    async fn what_cannot_be_read_neither_starts_a_reset_nor_ends_one() {
        struct Gone;
        impl Source for Gone {
            fn read(&self) -> std::io::Result<Option<Reading>> {
                Ok(None)
            }
        }
        let mut judge = Judge::new(|_, _| unreachable!("there is no reading"));
        assert!(!still_bad(&Gone, &mut judge, recovery::Check::Before).await);
        assert!(still_bad(&Gone, &mut judge, CYCLED).await);
    }

    #[test]
    fn a_long_wait_is_not_slept_through() {
        // It is over as soon as no light is connected, so ask again before.
        let mut w = Watched::new(Stalled::default());
        w.bad = Some(clock::now());
        w.answered("hci0", Outcome::NotDue(Duration::from_secs(7200)));
        assert!(w.wants_reset(clock::now() + 59 * SEC).is_none());
        assert!(w.wants_reset(clock::now() + 61 * SEC).is_some());
    }

    #[test]
    fn the_limits_outlast_what_is_normal() {
        // 32 s is the longest a link may take to close or time out.
        const { assert!(CLOSING_AFTER.as_secs() >= 3 * 32) };
        const { assert!(STALLED_AFTER.as_secs() >= 2 * 45) };
        assert!(links::HALF_CLOSED_AFTER < STALLED_AFTER);
        assert!(CLOSING_AFTER < crate::outage::RESET_AFTER);
        // A scan in no hurry comes once every 68 s; three of them have to fit.
        assert!(DISCOVERY_STUCK_AFTER > 2 * Duration::from_secs(68));
    }
}
