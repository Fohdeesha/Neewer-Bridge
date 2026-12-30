//! Resetting the Bluetooth stack, for faults nothing smaller can clear.
//!
//! There are two steps, both Linux only, and both hit every light: they drop
//! and reconnect.
//!
//! 1. **Power-cycle the adapter** (BlueZ's `Adapter1.Powered`, off then on).
//!    Clears BlueZ's idea of who is connected, the kernel's connections and
//!    discovery state, and the controller itself.
//! 2. **Restart bluetoothd** (`RestartUnit(bluetooth.service)`, over D-Bus).
//!    Rebuilds the daemon's state from nothing.
//!
//! Several checks can ask for one ([`Problem`]). They all come through
//! [`Recovery`], which works on one request at a time, looks again before and
//! after every step, and spends **one budget** for all of them (see
//! [`hold_off`]). So whichever check is unhappy, and even if one of them is
//! wrong, the lights that work are dropped only so often.
//!
//! `[ble] stale_link_recovery` says how far this may go: `auto` both steps,
//! `adapter` the first only, `off` neither (the problem is logged and left to
//! the user).

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::future::BoxFuture;
use tokio::sync::watch;
use tracing::{field, info, warn};

use crate::clock;
use crate::links::KernelLinks;
use crate::logging::one_line;
use crate::scan::ScanCoordinator;

/// How far recovery may go: `[ble] stale_link_recovery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryMode {
    /// Power-cycle the adapter; if that does not help, restart bluetoothd.
    Auto,
    /// Power-cycle the adapter only.
    Adapter,
    /// Never touch the adapter or the daemon.
    Off,
}

impl RecoveryMode {
    pub const NAMES: [&'static str; 3] = ["auto", "adapter", "off"];

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "adapter" => Some(Self::Adapter),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Adapter => "adapter",
            Self::Off => "off",
        }
    }

    /// The steps this mode allows, in the order they are tried.
    fn ladder(self) -> &'static [Step] {
        match self {
            Self::Auto => &[Step::CycleAdapter, Step::RestartDaemon],
            Self::Adapter => &[Step::CycleAdapter],
            Self::Off => &[],
        }
    }
}

impl std::fmt::Display for RecoveryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a reset is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The platform calls a light connected but there is no link (`light.rs`).
    StaleRecord,
    /// No discovery scan can be started (`scan.rs`).
    ScanBlocked,
    /// Writes are accepted but nothing leaves the adapter (`controller.rs`).
    ControllerStalled,
    /// Nothing is heard while no light is connected (`controller.rs`).
    ControllerDeaf,
    /// Scans are accepted but no command reaches the controller
    /// (`controller.rs`).
    DiscoveryStuck,
    /// The kernel cannot finish closing a light's connection (`controller.rs`).
    KernelStuck,
    /// A light is heard advertising but is never reached (`light.rs`).
    LightUnreachable,
    /// bluetoothd runs and answers nobody (`bridge.rs`).
    DaemonSilent,
    /// A person asked for it ([`Recovery::reset_now`]).
    Requested,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Problem::StaleRecord => "stale device record",
            Problem::ScanBlocked => "blocked discovery scan",
            Problem::ControllerStalled => "stalled controller",
            Problem::ControllerDeaf => "deaf controller",
            Problem::DiscoveryStuck => "stuck discovery",
            Problem::KernelStuck => "connection stuck closing",
            Problem::LightUnreachable => "unreachable light",
            Problem::DaemonSilent => "silent bluetoothd",
            Problem::Requested => "asked for by hand",
        })
    }
}

impl Problem {
    /// How long a step gets to show results before the next one runs. Some
    /// problems can be judged right away. A controller fault, or what keeps a
    /// light out, is only over when a light comes back, which takes them up to
    /// 49 s after a power-cycle (measured), and a connection may take 32 s to
    /// close normally.
    fn settle_limit(self) -> Duration {
        match self {
            Problem::StaleRecord | Problem::ScanBlocked | Problem::Requested => SETTLE,
            Problem::KernelStuck => Duration::from_secs(40),
            Problem::ControllerStalled
            | Problem::ControllerDeaf
            | Problem::DiscoveryStuck
            | Problem::LightUnreachable
            | Problem::DaemonSilent => Duration::from_secs(90),
        }
    }

    /// The steps `mode` allows for this, in the order they are tried.
    fn ladder(self, mode: RecoveryMode) -> &'static [Step] {
        let all = mode.ladder();
        match self {
            // The power-cycle is bluetoothd's to do.
            Problem::DaemonSilent => all.strip_prefix(&[Step::CycleAdapter]).unwrap_or(all),
            _ => all,
        }
    }

    /// Whether the subject of a request for this is a light's label.
    fn is_about_a_light(self) -> bool {
        matches!(self, Problem::StaleRecord | Problem::LightUnreachable)
    }
}

/// One rung of the ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    CycleAdapter,
    RestartDaemon,
}

impl Step {
    /// The least time between two runs of this step, whoever asks.
    fn min_gap(self) -> Duration {
        match self {
            Step::CycleAdapter => ADAPTER_CYCLE_MIN_GAP,
            Step::RestartDaemon => DAEMON_RESTART_MIN_GAP,
        }
    }
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Step::CycleAdapter => "adapter power-cycle",
            Step::RestartDaemon => "bluetoothd restart",
        })
    }
}

/// Lights take most of a minute to reconnect after a power-cycle, so two
/// faults found moments apart share one.
pub const ADAPTER_CYCLE_MIN_GAP: Duration = Duration::from_secs(120);
pub const DAEMON_RESTART_MIN_GAP: Duration = Duration::from_secs(600);
/// The same for [`Recovery::reset_now`]: a person may be quicker.
pub const MANUAL_MIN_GAP: Duration = Duration::from_secs(30);
/// How often the problem is looked at again after a step.
const SETTLE: Duration = Duration::from_secs(4);
/// Whoever is told to wait asks again within this all the same: the wait is
/// over early when the last light drops.
pub const ASK_WITHIN: Duration = Duration::from_secs(60);

/// A problem that is back this soon after the reset that cleared it was not
/// cleared for good: the next step is due, not the same one again.
const RELAPSE: Duration = Duration::from_secs(10 * 60);

/// How long there must have been nobody to drop before a reset counts as
/// costing nothing: when the bridge has just started again no light is
/// connected, and all of them are about to be.
const DARK_AFTER: Duration = Duration::from_secs(60);

/// The longest a step can take by its own time limits, and a little more.
const STEP_AT_MOST: Duration = Duration::from_secs(120);

/// How long a reset is remembered, and counts against the next one.
pub const BUDGET_WINDOW: Duration = Duration::from_secs(24 * 3600);
/// The least time from one automatic reset to the next, by how many count
/// against it (see [`hold_off`]). The last one holds from there on.
const WAITS: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(10 * 60),
    Duration::from_secs(30 * 60),
    Duration::from_secs(60 * 60),
    Duration::from_secs(2 * 60 * 60),
];

/// How a reset went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetResult {
    /// It is running, or has run and is being judged.
    Running,
    /// It could not be carried out.
    Failed,
    /// It ran. Nothing judged whether it helped.
    Done,
    /// It ran and the problem was gone.
    Helped,
    /// It ran and the problem was still there.
    DidNotHelp,
}

/// One reset, as remembered for [`BUDGET_WINDOW`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetRecord {
    /// When it started.
    pub at: Instant,
    pub step: Step,
    pub problem: Problem,
    /// The light's label, or what else it was about.
    pub subject: String,
    /// How many lights had a session, so were dropped by it.
    pub dropped: usize,
    pub result: ResetResult,
    /// The first step of its request, not a follow-up.
    opened: bool,
}

/// Every reset of the last [`BUDGET_WINDOW`], shared by every [`Recovery`] the
/// process builds: an in-process restart of the bridge must not hand out a
/// fresh budget.
#[derive(Debug, Default)]
pub struct History {
    /// Held while a request is worked on: one at a time.
    turn: tokio::sync::Mutex<()>,
    /// Oldest first.
    resets: Mutex<VecDeque<ResetRecord>>,
    /// When each step that is being carried out began ([`Stepping`]).
    steps: watch::Sender<Vec<Instant>>,
}

pub type SharedHistory = Arc<History>;

/// Held by whoever carries out a step, until it is over. That can be later than
/// anybody waits for it, if the bridge restarts in the meantime.
struct Stepping {
    history: SharedHistory,
    began: Instant,
}

impl Stepping {
    fn begin(history: &SharedHistory) -> Self {
        let began = clock::now();
        history.steps.send_modify(|steps| steps.push(began));
        Self { history: history.clone(), began }
    }
}

impl Drop for Stepping {
    fn drop(&mut self) {
        self.history.steps.send_modify(|steps| steps.retain(|began| *began != self.began));
    }
}

impl History {
    fn resets(&self) -> std::sync::MutexGuard<'_, VecDeque<ResetRecord>> {
        self.resets.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The resets still remembered, oldest first. Never waits for one that is
    /// running.
    pub fn recent(&self) -> Vec<ResetRecord> {
        let now = clock::now();
        let mut held = self.resets();
        held.retain(|r| now.saturating_duration_since(r.at) < BUDGET_WINDOW);
        held.iter().cloned().collect()
    }

    /// Note a reset that never ran, for the tests of what reads the history.
    #[cfg(test)]
    pub(crate) fn pretend(&self, at: Instant, problem: Problem, subject: &str) {
        let (step, result) = (Step::CycleAdapter, ResetResult::Done);
        self.resets().push_back(ResetRecord { at, step, problem, subject: subject.into(), dropped: 0, result, opened: true });
    }

    /// Note a reset that is about to run. Only under `turn`, so the newest
    /// record is always the one running.
    fn begin(&self, record: ResetRecord) -> Noted<'_> {
        self.resets().push_back(record);
        Noted { history: self }
    }

    fn finish(&self, result: ResetResult) {
        if let Some(r) = self.resets().back_mut() {
            r.result = result;
        }
    }
}

/// The record of the reset now running. Dropped without a result (the bridge
/// stopped, or nothing judges it), the reset counts as [`ResetResult::Done`].
struct Noted<'a> {
    history: &'a History,
}

impl Noted<'_> {
    fn finish(self, result: ResetResult) {
        self.history.finish(result);
        std::mem::forget(self);
    }
}

impl Drop for Noted<'_> {
    fn drop(&mut self) {
        self.history.finish(ResetResult::Done);
    }
}

/// How much longer an automatic reset for `request` has to wait, given the
/// `resets` so far and whether it is `dark`: nobody is connected. Pure.
///
/// Two kinds of earlier reset count against the next:
///
/// - those that dropped a light that was working, as long as there is anything
///   to drop. In the dark a reset costs nothing, and a dark fleet should not
///   wait for one. On a stalled controller the connected lights are dark too,
///   so for that at most one of these counts;
/// - those that ran since this problem began, one per request: it is still
///   there, so more of them are not likely to help either.
///
/// The more that count, the longer the wait since the last ([`WAITS`]). Resets
/// a person asked for never count.
fn hold_off(resets: &[ResetRecord], request: Request<'_>, dark: bool, now: Instant) -> Duration {
    let automatic = || resets.iter().filter(|r| r.problem != Problem::Requested);
    let Some(last) = automatic().next_back() else { return Duration::ZERO };
    let most = match request.problem {
        _ if dark => 0,
        Problem::ControllerStalled => 1,
        _ => usize::MAX,
    };
    let costly = automatic().filter(|r| r.dropped > 0 && r.result != ResetResult::Failed).count().min(most);
    let useless =
        automatic().filter(|r| r.at >= request.since && r.opened && r.result != ResetResult::Helped).count();
    let wait = WAITS[(costly + useless).min(WAITS.len() - 1)];
    wait.saturating_sub(now.saturating_duration_since(last.at))
}

/// How long until `step` may run again after its last run. Pure.
fn gap_left(resets: &[ResetRecord], step: Step, now: Instant) -> Duration {
    match resets.iter().rfind(|r| r.step == step) {
        Some(r) => step.min_gap().saturating_sub(now.saturating_duration_since(r.at)),
        None => Duration::ZERO,
    }
}

/// What a request may do.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// These steps, in order, as far as it takes.
    Run(Vec<Step>),
    /// Nothing yet; ask again in this long.
    Wait(Duration),
}

/// What `request` may do at `now`. Pure.
///
/// A step that has run since the problem began has been tried for it, whoever
/// asked, so the next one up is due. The same goes for one that cleared it a
/// moment before, only for it to come back. One that could not be carried out
/// the last time is not counted on. Once none is left they start over. A step
/// that ran shortly BEFORE the problem began was not tried for it: it is due
/// again after its gap, and that is waited for rather than skipped.
fn plan(mode: RecoveryMode, resets: &[ResetRecord], request: Request<'_>, dark: bool, now: Instant) -> Plan {
    let (since, ladder) = (request.since, request.problem.ladder(mode));
    if ladder.is_empty() {
        return Plan::Run(Vec::new());
    }
    // What somebody else's reset has just done may cure this too. Give it the
    // time that takes to show.
    let settling = resets
        .iter()
        .rfind(|r| r.at >= since && r.result != ResetResult::Failed)
        .map_or(Duration::ZERO, |r| request.problem.settle_limit().saturating_sub(now.saturating_duration_since(r.at)));
    let wait = hold_off(resets, request, dark, now).max(settling);
    if !wait.is_zero() {
        return Plan::Wait(wait);
    }
    let came_back = |r: &ResetRecord| {
        r.result == ResetResult::Helped
            && (r.problem, r.subject.as_str()) == (request.problem, request.subject)
            && since.saturating_duration_since(r.at) <= RELAPSE
    };
    let of = |step: Step| resets.iter().filter(move |r| r.step == step);
    let refused = |step| of(step).next_back().is_some_and(|r| r.result == ResetResult::Failed);
    let tried = |step| of(step).any(|r| r.result != ResetResult::Failed && (r.at >= since || came_back(r)));
    let next = ladder.iter().position(|&s| !tried(s) && !refused(s)).unwrap_or(0);
    // The next one may have to keep its distance from its last run for a while
    // yet. One before it that need not is better than none.
    let left = |i: usize| gap_left(resets, ladder[i], now);
    let from = (0..=next).rev().min_by_key(|&i| left(i)).unwrap_or(next);
    if !left(from).is_zero() {
        return Plan::Wait(left(from));
    }
    Plan::Run((from..ladder.len()).filter(|&i| left(i).is_zero()).map(|i| ladder[i]).collect())
}

/// A problem somebody wants cleared.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub problem: Problem,
    /// The light's label, or what else it is about, for the log.
    pub subject: &'a str,
    /// Since when, as well as the caller knows (see [`plan`]).
    pub since: Instant,
}

/// When a request's problem is being looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Before any step has run.
    Before,
    /// After `step` ran; `first` marks the first look after it, for a judge
    /// that needs a baseline taken after the step.
    After { step: Step, first: bool },
}

/// What became of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The problem was gone before anything ran.
    AlreadyClear,
    /// This step cleared it.
    Cleared(Step),
    /// What ran did not clear it. Ask again; [`Outcome::NotDue`] says when.
    StillBad,
    /// Nothing could be carried out. Ask again, as above.
    CouldNotRun,
    /// No reset is due for this long, as things are ([`ASK_WITHIN`]).
    NotDue(Duration),
    /// `stale_link_recovery = "off"`.
    Disabled,
}

/// What [`Recovery::recover_blind`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// It ran; whether it helped is the caller's to see.
    Ran,
    /// It could not be carried out.
    Failed,
    /// It is not due for this long, as things are ([`ASK_WITHIN`]).
    NotDue(Duration),
    /// `stale_link_recovery` does not allow it.
    Disabled,
}

/// What [`Recovery::reset_now`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualReset {
    Ran,
    Failed(String),
    /// Another reset is running or being judged.
    Busy,
    /// The adapter was power-cycled moments ago; allowed again in this long.
    TooSoon(Duration),
    /// Not on this platform.
    Unsupported,
}

/// Carries out a step on the adapter with the given platform id.
type StepFn = Arc<dyn Fn(Step, String, Stepping) -> BoxFuture<'static, Result<()>> + Send + Sync>;

/// The one way to reset the Bluetooth stack. One per bridge run, shared by the
/// light actors, the scan coordinator and the controller checks.
pub struct Recovery {
    mode: RecoveryMode,
    /// The adapter's platform id (`hci0`).
    adapter_id: String,
    history: SharedHistory,
    /// Knows how many lights a reset would drop.
    scan: Arc<ScanCoordinator>,
    /// The kernel's connections, logged with every reset.
    links: Arc<KernelLinks>,
    carry_out: StepFn,
    /// Whether the steps exist on this platform.
    supported: bool,
    /// Outstanding [`Truce`]s.
    truces: Arc<AtomicUsize>,
}

/// See [`Recovery::truce`].
#[derive(Debug)]
pub struct Truce(Arc<AtomicUsize>);

impl Drop for Truce {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Recovery {
    pub fn new(
        mode: RecoveryMode,
        adapter_id: String,
        history: SharedHistory,
        scan: Arc<ScanCoordinator>,
        links: Arc<KernelLinks>,
    ) -> Self {
        Self {
            mode,
            adapter_id,
            history,
            scan,
            links,
            carry_out: Arc::new(|step, adapter, held| Box::pin(platform::carry_out(step, adapter, held))),
            supported: cfg!(target_os = "linux"),
            truces: Arc::default(),
        }
    }

    /// No automatic reset until the guard is dropped: a light is being sent new
    /// firmware, and would have to start over. A controller that has really died
    /// ends that within seconds, and with it the truce.
    pub fn truce(&self) -> Truce {
        self.truces.fetch_add(1, Ordering::SeqCst);
        Truce(self.truces.clone())
    }

    /// For tests: `answer` stands in for the platform.
    #[cfg(test)]
    pub(crate) fn carrying_out(mut self, answer: impl Fn(Step) -> Result<()> + Send + Sync + 'static) -> Self {
        self.supported = true;
        self.carry_out = Arc::new(move |step, _, held| {
            let answer = answer(step);
            Box::pin(async move {
                let _held = held;
                answer
            })
        });
        self
    }

    /// For tests: every step takes so long.
    #[cfg(test)]
    pub(crate) fn taking(mut self, time: Duration) -> Self {
        let carry_out = self.carry_out;
        self.carry_out = Arc::new(move |step, adapter, held| {
            let done = carry_out(step, adapter, held);
            Box::pin(async move {
                tokio::time::sleep(time).await;
                done.await
            })
        });
        self
    }

    pub fn mode(&self) -> RecoveryMode {
        self.mode
    }

    /// Every reset of the last 24 hours, oldest first, including one that is
    /// running.
    pub fn recent_resets(&self) -> Vec<ResetRecord> {
        self.history.recent()
    }

    /// How long there has been nobody for a reset to drop: no light has been
    /// connected, and nothing else is, through this adapter.
    pub fn dark_for(&self, now: Instant) -> Duration {
        if self.links.others_up(now) { Duration::ZERO } else { self.scan.dark_for(now) }
    }

    /// Whether a request is being worked on, so that another has to wait.
    pub fn is_busy(&self) -> bool {
        self.history.turn.try_lock().is_err()
    }

    /// Wait until no step is being carried out; returns whether one was. Who
    /// asks something of the adapter in the middle of one brings it back up too
    /// soon, and leaving a scan while the power-off is on its way crashes
    /// bluetoothd (5.66 and 5.82 at least). One that hangs is not waited for.
    pub async fn step_over(&self) -> bool {
        let mut steps = self.history.steps.subscribe();
        let mut waited = false;
        loop {
            let now = clock::now();
            let left = |began: &Instant| STEP_AT_MOST.saturating_sub(now.saturating_duration_since(*began));
            let longest = steps.borrow_and_update().iter().map(left).max().unwrap_or_default();
            if longest.is_zero() {
                return waited;
            }
            waited = true;
            let _ = tokio::time::timeout(longest, steps.changed()).await;
        }
    }

    fn plan(&self, request: Request<'_>) -> Plan {
        let now = clock::now();
        if self.truces.load(Ordering::SeqCst) > 0 {
            return Plan::Wait(ASK_WITHIN);
        }
        plan(self.mode, &self.history.recent(), request, self.dark_for(now) >= DARK_AFTER, now)
    }

    /// Try to clear a problem. `still_bad` looks whether it is still there
    /// (`true`); it is asked before anything runs and after every step, so no
    /// step runs for a problem that has gone.
    ///
    /// Requests take turns. One that had to wait looks again first: what the
    /// one before it did has often helped it too.
    pub async fn recover<F, Fut>(&self, request: Request<'_>, still_bad: F) -> Outcome
    where
        F: Fn(Check) -> Fut,
        Fut: Future<Output = bool>,
    {
        let _turn = self.history.turn.lock().await;
        if !still_bad(Check::Before).await {
            return Outcome::AlreadyClear;
        }
        if self.mode == RecoveryMode::Off {
            return Outcome::Disabled;
        }
        let steps = match self.plan(request) {
            Plan::Run(steps) => steps,
            Plan::Wait(wait) => return Outcome::NotDue(wait),
        };
        let mut outcome = Outcome::CouldNotRun;
        for (i, step) in steps.into_iter().enumerate() {
            let (noted, ran) = self.run(request, step, i == 0).await;
            if ran.is_err() {
                noted.finish(ResetResult::Failed);
                continue;
            }
            if self.has_cleared(request.problem, step, &still_bad).await {
                noted.finish(ResetResult::Helped);
                return Outcome::Cleared(step);
            }
            noted.finish(ResetResult::DidNotHelp);
            warn!(
                problem = %request.problem, light = light_of(request), step = %step,
                "the reset did not clear the problem"
            );
            outcome = Outcome::StillBad;
        }
        outcome
    }

    /// Look every [`SETTLE`], for as long as the problem allows, whether `step`
    /// has cleared it.
    async fn has_cleared<F, Fut>(&self, problem: Problem, step: Step, still_bad: &F) -> bool
    where
        F: Fn(Check) -> Fut,
        Fut: Future<Output = bool>,
    {
        let give_up_at = clock::now() + problem.settle_limit();
        let mut first = true;
        loop {
            tokio::time::sleep(SETTLE).await;
            if !still_bad(Check::After { step, first }).await {
                return true;
            }
            first = false;
            if clock::now() >= give_up_at {
                return false;
            }
        }
    }

    /// Run one step, the one that is due, without judging it: for a problem
    /// whose own retries show whether it helped, and have to wait while this
    /// runs.
    pub async fn recover_blind(&self, request: Request<'_>) -> StepOutcome {
        let _turn = self.history.turn.lock().await;
        let step = match self.plan(request) {
            Plan::Run(steps) => match steps.first() {
                Some(&step) => step,
                None => return StepOutcome::Disabled,
            },
            Plan::Wait(wait) => return StepOutcome::NotDue(wait),
        };
        let (noted, ran) = self.run(request, step, true).await;
        match ran {
            Ok(()) => {
                noted.finish(ResetResult::Done);
                StepOutcome::Ran
            }
            Err(_) => {
                noted.finish(ResetResult::Failed);
                StepOutcome::Failed
            }
        }
    }

    /// Power-cycle the adapter because a person asked, whatever
    /// `stale_link_recovery` and the budget say. Answers at once if another
    /// reset is running; the automatic ones keep their distance from this one.
    pub async fn reset_now(&self, subject: &str) -> ManualReset {
        if !self.supported {
            return ManualReset::Unsupported;
        }
        let Ok(_turn) = self.history.turn.try_lock() else { return ManualReset::Busy };
        let now = clock::now();
        if let Some(last) = self.history.recent().iter().rfind(|r| r.step == Step::CycleAdapter) {
            let left = MANUAL_MIN_GAP.saturating_sub(now.saturating_duration_since(last.at));
            if !left.is_zero() {
                return ManualReset::TooSoon(left);
            }
        }
        let request = Request { problem: Problem::Requested, subject, since: now };
        let (noted, ran) = self.run(request, Step::CycleAdapter, true).await;
        match ran {
            Ok(()) => {
                noted.finish(ResetResult::Done);
                ManualReset::Ran
            }
            Err(e) => {
                noted.finish(ResetResult::Failed);
                ManualReset::Failed(one_line(&e))
            }
        }
    }

    /// Announce, note and carry out one step. The caller finishes the note.
    async fn run(&self, request: Request<'_>, step: Step, opened: bool) -> (Noted<'_>, Result<()>) {
        let dropped = self.scan.connected();
        let what = match step {
            Step::CycleAdapter => "power-cycling the Bluetooth adapter; every light drops and reconnects",
            Step::RestartDaemon => "restarting bluetoothd (systemd bluetooth.service); every light drops and reconnects",
        };
        warn!(
            problem = %request.problem, light = light_of(request), adapter = %self.adapter_id,
            lights_connected = dropped, kernel_links = %self.links.summary(clock::now()), "{what}"
        );
        let noted = self.history.begin(ResetRecord {
            at: clock::now(),
            step,
            problem: request.problem,
            subject: request.subject.to_string(),
            dropped,
            result: ResetResult::Running,
            opened,
        });
        let ran = (self.carry_out)(step, self.adapter_id.clone(), Stepping::begin(&self.history)).await;
        match &ran {
            Ok(()) => info!(step = %step, "done"),
            Err(e) => warn!(
                problem = %request.problem, light = light_of(request), step = %step, error = %one_line(e),
                "the reset could not be carried out"
            ),
        }
        (noted, ran)
    }
}

/// The `light` field of a request's log lines, for a request about one.
fn light_of(request: Request<'_>) -> Option<field::DisplayValue<&str>> {
    request.problem.is_about_a_light().then(|| field::display(request.subject))
}

/// The platform's object path for a BlueZ adapter id such as `hci0`. Only the
/// characters D-Bus allows in a path element are accepted, so an unexpected
/// id can't be turned into a path that names something else.
pub fn adapter_object_path(adapter_id: &str) -> Result<String> {
    if adapter_id.is_empty() || !adapter_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        anyhow::bail!("unexpected adapter id {adapter_id:?} (expected something like hci0)");
    }
    Ok(format!("/org/bluez/{adapter_id}"))
}

/// Steps being carried out, process-wide.
static IN_PROGRESS: AtomicUsize = AtomicUsize::new(0);

/// Held from before a step is handed to its thread until it is over.
struct InProgress(());

impl InProgress {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn begin() -> Self {
        IN_PROGRESS.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for InProgress {
    fn drop(&mut self) {
        IN_PROGRESS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Before the process exits: wait up to `limit` for a step that is being
/// carried out. Exiting between an adapter's power-off and its power-on would
/// leave it off. Returns whether there is none left.
pub fn wait_for_step(limit: Duration) -> bool {
    let started = Instant::now();
    while IN_PROGRESS.load(Ordering::SeqCst) > 0 {
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[cfg(target_os = "linux")]
mod platform {
    //! The two steps, over the system bus on a connection of their own, opened
    //! for the call and closed after it, so a reply that never comes cannot
    //! hold a slot on the bridge's BLE session.

    use std::time::Duration;

    use anyhow::{bail, Context, Result};
    use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
    use dbus::blocking::Connection;

    use super::{InProgress, Step, Stepping};

    /// Generous: a reply to either call normally arrives within a second.
    const CALL_TIMEOUT: Duration = Duration::from_secs(15);
    /// Between power-off and power-on: powering straight back on while the
    /// kernel is still closing the links can fail (BlueZ then says
    /// "Authentication Failed").
    const POWER_OFF_SETTLE: Duration = Duration::from_secs(3);
    /// Between tries to power back on, and how many there are. An adapter left
    /// off takes every light with it, so this does not give up easily.
    const POWER_ON_RETRY: Duration = Duration::from_secs(5);
    const POWER_ON_TRIES: u32 = 4;

    /// `HCIDEVDOWN`, `_IOW('H', 202, int)`, from `include/net/bluetooth/hci_sock.h`.
    pub(super) const HCIDEVDOWN: libc::c_ulong = 0x4004_48CA;

    pub(super) async fn carry_out(step: Step, adapter_id: String, held: Stepping) -> Result<()> {
        match step {
            Step::CycleAdapter => power_cycle_adapter(&adapter_id, held).await,
            Step::RestartDaemon => restart_bluetoothd(held).await,
        }
    }

    /// Take adapter `index` down the way `hciconfig hciN down` does. The
    /// ordinary power-off first stops any discovery and gives up if the
    /// controller refuses, so a stuck discovery also blocks the power-cycle
    /// that would clear it (BlueZ answers "Busy"). This asks the controller
    /// nothing. Needs CAP_NET_ADMIN.
    fn hci_dev_down(index: u16) -> std::io::Result<()> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        /// `BTPROTO_HCI`.
        const BTPROTO_HCI: libc::c_int = 1;
        // SAFETY: plain socket(2) with constant arguments; the result is checked.
        let fd = unsafe { libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created, checked, and is owned by nothing else.
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: HCIDEVDOWN takes the device index by value; nothing is borrowed.
        let rc = unsafe { libc::ioctl(sock.as_raw_fd(), HCIDEVDOWN, libc::c_ulong::from(index)) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    async fn power_cycle_adapter(adapter_id: &str, held: Stepping) -> Result<()> {
        let path = super::adapter_object_path(adapter_id)?;
        let index = crate::hci::hci_index(adapter_id);
        let busy = (InProgress::begin(), held);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let _busy = busy;
            let conn = Connection::new_system().context("connecting to the system D-Bus")?;
            let proxy = conn.with_proxy("org.bluez", path.as_str(), CALL_TIMEOUT);
            if let Err(e) = proxy.set("org.bluez.Adapter1", "Powered", false) {
                let refused = anyhow::Error::from(e).context("powering the adapter off");
                let Some(index) = index else { return Err(refused) };
                if let Err(down) = hci_dev_down(index) {
                    return Err(refused.context(format!("taking the device down instead failed too: {down}")));
                }
                tracing::warn!(
                    error = %format!("{refused:#}"),
                    "the adapter refused to power off; took the device down directly instead"
                );
            }
            let mut powered_on = Ok(());
            for attempt in 0..POWER_ON_TRIES {
                std::thread::sleep(if attempt == 0 { POWER_OFF_SETTLE } else { POWER_ON_RETRY });
                powered_on = proxy
                    .set("org.bluez.Adapter1", "Powered", true)
                    .context("powering the adapter back on");
                if powered_on.is_ok() {
                    break;
                }
            }
            powered_on?;
            // Never leave the adapter off on a "success": read the state back.
            let powered: bool = proxy
                .get("org.bluez.Adapter1", "Powered")
                .context("reading the adapter's Powered state back")?;
            if !powered {
                bail!("the adapter still reports Powered = false after the cycle");
            }
            Ok(())
        })
        .await
        .context("adapter power-cycle task")?
    }

    async fn restart_bluetoothd(held: Stepping) -> Result<()> {
        let busy = (InProgress::begin(), held);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let _busy = busy;
            let conn = Connection::new_system().context("connecting to the system D-Bus")?;
            let proxy =
                conn.with_proxy("org.freedesktop.systemd1", "/org/freedesktop/systemd1", CALL_TIMEOUT);
            let (_job,): (dbus::Path,) = proxy
                .method_call(
                    "org.freedesktop.systemd1.Manager",
                    "RestartUnit",
                    ("bluetooth.service", "replace"),
                )
                .context("asking systemd to restart bluetooth.service")?;
            Ok(())
        })
        .await
        .context("bluetoothd restart task")?
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use anyhow::{bail, Result};

    use super::{Step, Stepping};

    pub(super) async fn carry_out(step: Step, _adapter_id: String, _held: Stepping) -> Result<()> {
        bail!("no {step} here: that exists only for BlueZ (Linux)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);
    const HOUR: Duration = Duration::from_secs(3600);

    /// A gate whose steps only write down that they ran.
    struct Rig {
        gate: Arc<Recovery>,
        ran: Arc<Mutex<Vec<Step>>>,
        scan: Arc<ScanCoordinator>,
        history: SharedHistory,
    }

    fn rig(mode: RecoveryMode) -> Rig {
        rig_with(mode, SharedHistory::default(), |_| Ok(()))
    }

    fn rig_with(
        mode: RecoveryMode,
        history: SharedHistory,
        answer: impl Fn(Step) -> Result<()> + Send + Sync + 'static,
    ) -> Rig {
        let ran = Arc::new(Mutex::new(Vec::new()));
        let scan = ScanCoordinator::new();
        let log = ran.clone();
        let gate = Recovery::new(mode, "hci0".into(), history.clone(), scan.clone(), Default::default())
            .carrying_out(move |step| {
                log.lock().unwrap().push(step);
                answer(step)
            });
        Rig { gate: Arc::new(gate), ran, scan, history }
    }

    impl Rig {
        fn ran(&self) -> Vec<Step> {
            self.ran.lock().unwrap().clone()
        }
    }

    fn about(problem: Problem) -> Request<'static> {
        Request { problem, subject: "TL21C", since: clock::now() }
    }

    /// [`super::hold_off`] for `problem`, that began at `since`.
    fn wait_for(problem: Problem, since: Instant, resets: &[ResetRecord], dark: bool, now: Instant) -> Duration {
        hold_off(resets, Request { problem, subject: "x", since }, dark, now)
    }

    fn record(at: Instant, step: Step, dropped: usize, result: ResetResult) -> ResetRecord {
        ResetRecord { at, step, problem: Problem::StaleRecord, subject: "x".into(), dropped, result, opened: true }
    }

    #[test]
    fn recovery_mode_parses_case_insensitively_and_rejects_the_rest() {
        assert_eq!(RecoveryMode::parse("auto"), Some(RecoveryMode::Auto));
        assert_eq!(RecoveryMode::parse(" Adapter "), Some(RecoveryMode::Adapter));
        assert_eq!(RecoveryMode::parse("OFF"), Some(RecoveryMode::Off));
        assert_eq!(RecoveryMode::parse("none"), None);
        assert_eq!(RecoveryMode::parse(""), None);
        for name in RecoveryMode::NAMES {
            assert_eq!(RecoveryMode::parse(name).unwrap().as_str(), name);
        }
    }

    #[test]
    fn a_reset_that_drops_working_lights_waits_longer_each_time() {
        use ResetResult::*;
        use Step::*;
        let t0 = Instant::now();
        let (lit, dark) = (false, true);
        let light = |resets: &[ResetRecord], dark, now| wait_for(Problem::StaleRecord, t0, resets, dark, now);
        // Each one helped, but dropped the lights that were working.
        let mut resets = Vec::new();
        assert_eq!(light(&resets, lit, t0), Duration::ZERO, "the first goes at once");
        for (n, wait) in [10 * MIN, 30 * MIN, HOUR, 2 * HOUR, 2 * HOUR, 2 * HOUR].into_iter().enumerate() {
            resets.push(record(t0, CycleAdapter, 3, Helped));
            assert_eq!(light(&resets, lit, t0), wait, "after {} resets", n + 1);
            // Counted from the last reset.
            assert_eq!(light(&resets, lit, t0 + wait), Duration::ZERO);
            assert_eq!(light(&resets, lit, t0 + wait - MIN), MIN);
            // In the dark there is nothing to lose.
            assert_eq!(light(&resets, dark, t0), Duration::ZERO);
            // On a stalled controller, hardly anything: every light is dark.
            assert_eq!(wait_for(Problem::ControllerStalled, t0, &resets, lit, t0), 10 * MIN);
        }
        // One that could not be carried out has dropped nobody.
        assert_eq!(light(&[record(t0 - HOUR, CycleAdapter, 3, Failed)], lit, t0 - HOUR), Duration::ZERO);
    }

    #[test]
    fn resets_that_do_not_help_wait_longer_even_on_a_dark_fleet() {
        use ResetResult::*;
        use Step::*;
        let t0 = Instant::now();
        let dark = |resets: &[ResetRecord], since| wait_for(Problem::ControllerDeaf, since, resets, true, t0);
        let lit = |resets: &[ResetRecord]| wait_for(Problem::StaleRecord, t0, resets, false, t0);
        // One request: the cycle and the restart after it. It counts once.
        let mut resets = vec![
            record(t0, CycleAdapter, 0, DidNotHelp),
            ResetRecord { opened: false, ..record(t0, RestartDaemon, 0, DidNotHelp) },
        ];
        assert_eq!(dark(&resets, t0), 10 * MIN);
        resets.push(record(t0, CycleAdapter, 0, Failed));
        assert_eq!(dark(&resets, t0), 30 * MIN);
        // They count for what they were run for, and not for what began later.
        assert_eq!(dark(&resets, t0 + MIN), Duration::ZERO);
        // One that helped somebody else is no sign that resets are useless.
        assert_eq!(dark(&[record(t0, CycleAdapter, 0, Helped)], t0), Duration::ZERO);
        // Both kinds add up: this one dropped a light and did not help.
        assert_eq!(lit(&[record(t0, CycleAdapter, 1, DidNotHelp)]), 30 * MIN);
        // What a person asked for never counts.
        let by_hand = ResetRecord { problem: Problem::Requested, ..record(t0, CycleAdapter, 4, Done) };
        assert_eq!(lit(&[by_hand.clone(), by_hand]), Duration::ZERO);
    }

    #[test]
    fn a_step_tried_since_the_problem_began_gives_way_to_the_next_one() {
        use ResetResult::*;
        use Step::*;
        let t0 = Instant::now();
        let ask = |since| Request { problem: Problem::StaleRecord, subject: "another", since };
        let auto = |resets: &[ResetRecord], since, now| plan(RecoveryMode::Auto, resets, ask(since), true, now);
        // Nothing run yet: both, in order; `adapter` stops at the first.
        assert_eq!(auto(&[], t0, t0), Plan::Run(vec![CycleAdapter, RestartDaemon]));
        assert_eq!(plan(RecoveryMode::Adapter, &[], ask(t0), true, t0), Plan::Run(vec![CycleAdapter]));

        // Another request's cycle ran while this one waited its turn and did
        // not help it: straight to the restart.
        let cycled = [record(t0 + MIN, CycleAdapter, 0, Helped)];
        assert_eq!(auto(&cycled, t0, t0 + MIN + SETTLE), Plan::Run(vec![RestartDaemon]));
        // The same cycle, a moment before the problem began: not tried for
        // this one, so its turn is waited for. bluetoothd is left alone.
        let began = t0 + MIN + SETTLE;
        assert_eq!(auto(&cycled, began, began), Plan::Wait(ADAPTER_CYCLE_MIN_GAP - SETTLE));
        assert_eq!(auto(&cycled, began, t0 + MIN + ADAPTER_CYCLE_MIN_GAP), Plan::Run(vec![CycleAdapter, RestartDaemon]));
        // One that could not be carried out is passed over for the other.
        let failed = [record(t0 + MIN, CycleAdapter, 0, Failed)];
        assert_eq!(auto(&failed, t0, t0 + HOUR), Plan::Run(vec![RestartDaemon]));
        // And if that is all there is left, they start over: a bridge that may
        // not restart services goes on power-cycling.
        let refused = [record(t0, CycleAdapter, 0, DidNotHelp), record(t0, RestartDaemon, 0, Failed)];
        assert_eq!(auto(&refused, t0, t0 + HOUR), Plan::Run(vec![CycleAdapter, RestartDaemon]));

        // Both tried: they start over, each once its gap has passed.
        let both = [record(t0, CycleAdapter, 0, Helped), record(t0, RestartDaemon, 0, Helped)];
        assert_eq!(auto(&both, t0, t0 + MIN), Plan::Wait(MIN));
        assert_eq!(auto(&both, t0, t0 + ADAPTER_CYCLE_MIN_GAP), Plan::Run(vec![CycleAdapter]));
        assert_eq!(auto(&both, t0, t0 + DAEMON_RESTART_MIN_GAP), Plan::Run(vec![CycleAdapter, RestartDaemon]));
        // A clock that appears to run backwards waits; it does not panic.
        assert!(matches!(auto(&both, t0, t0 - MIN), Plan::Wait(_)));
    }

    #[test]
    fn a_problem_that_comes_straight_back_gets_the_next_step() {
        use ResetResult::*;
        use Step::*;
        let t0 = Instant::now();
        let ask = |subject, since| Request { problem: Problem::StaleRecord, subject, since };
        let auto = |resets: &[ResetRecord], request, now| plan(RecoveryMode::Auto, resets, request, true, now);
        // The cycle cleared this light's record, and 50 s later it is stale
        // again. Another light's is a new problem.
        let (cycled, back) = ([record(t0, CycleAdapter, 0, Helped)], t0 + Duration::from_secs(50));
        assert_eq!(auto(&cycled, ask("x", back), t0 + HOUR), Plan::Run(vec![RestartDaemon]));
        assert_eq!(auto(&cycled, ask("y", back), t0 + HOUR), Plan::Run(vec![CycleAdapter, RestartDaemon]));
        // So is the same one much later.
        assert_eq!(auto(&cycled, ask("x", t0 + HOUR), t0 + HOUR), Plan::Run(vec![CycleAdapter, RestartDaemon]));
        // The next step has only just run for something else: rather the same
        // one again than none, until it is due.
        let mut busy = vec![record(t0 - 2 * MIN, RestartDaemon, 0, Done), record(t0, CycleAdapter, 0, Helped)];
        assert_eq!(auto(&busy, ask("x", back), back), Plan::Wait(ADAPTER_CYCLE_MIN_GAP - Duration::from_secs(50)));
        assert_eq!(auto(&busy, ask("x", back), t0 + 2 * MIN), Plan::Run(vec![CycleAdapter]));
        assert_eq!(auto(&busy, ask("x", back), t0 + 8 * MIN), Plan::Run(vec![RestartDaemon]));
        // It was refused earlier: the same one again.
        busy[0].result = Failed;
        assert_eq!(auto(&busy, ask("x", back), t0 + 8 * MIN), Plan::Run(vec![CycleAdapter, RestartDaemon]));
    }

    #[test]
    fn somebody_elses_reset_gets_the_time_to_help_too() {
        let t0 = Instant::now();
        let deaf = Request { problem: Problem::ControllerDeaf, subject: "controller", since: t0 };
        let cycled = [record(t0 + MIN, Step::CycleAdapter, 0, ResetResult::Helped)];
        let at = |secs| plan(RecoveryMode::Auto, &cycled, deaf, true, t0 + MIN + Duration::from_secs(secs));
        assert_eq!(at(4), Plan::Wait(Duration::from_secs(86)));
        assert_eq!(at(90), Plan::Run(vec![Step::RestartDaemon]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_problem_is_looked_at_before_and_after_every_step() {
        // Gone before anything ran.
        let r = rig(RecoveryMode::Auto);
        let outcome = r.gate.recover(about(Problem::StaleRecord), |check| async move {
            assert_eq!(check, Check::Before);
            false
        });
        assert_eq!(outcome.await, Outcome::AlreadyClear);
        assert!(r.ran().is_empty());

        // Cleared by the first step, so the second never runs.
        let looks = Mutex::new(Vec::new());
        let outcome = r.gate.recover(about(Problem::StaleRecord), |check| {
            looks.lock().unwrap().push(check);
            async move { check == Check::Before }
        });
        assert_eq!(outcome.await, Outcome::Cleared(Step::CycleAdapter));
        assert_eq!(r.ran(), [Step::CycleAdapter]);
        assert_eq!(looks.into_inner().unwrap(), [Check::Before, Check::After { step: Step::CycleAdapter, first: true }]);
        let seen = r.gate.recent_resets();
        assert_eq!(seen.len(), 1);
        assert_eq!((seen[0].result, seen[0].problem), (ResetResult::Helped, Problem::StaleRecord));
        assert_eq!(seen[0].subject, "TL21C");

        // Never cleared: both steps, then it says so.
        let r = rig(RecoveryMode::Auto);
        assert_eq!(r.gate.recover(about(Problem::ControllerDeaf), |_| async { true }).await, Outcome::StillBad);
        assert_eq!(r.ran(), [Step::CycleAdapter, Step::RestartDaemon]);
        assert!(r.gate.recent_resets().iter().all(|r| r.result == ResetResult::DidNotHelp));
    }

    #[tokio::test(start_paused = true)]
    async fn off_touches_nothing_and_adapter_never_restarts_the_daemon() {
        let r = rig(RecoveryMode::Off);
        for problem in [Problem::StaleRecord, Problem::ControllerDeaf, Problem::ScanBlocked] {
            assert_eq!(r.gate.recover(about(problem), |_| async { true }).await, Outcome::Disabled);
        }
        for problem in [Problem::LightUnreachable, Problem::DaemonSilent] {
            assert_eq!(r.gate.recover_blind(about(problem)).await, StepOutcome::Disabled);
        }
        assert!(r.ran().is_empty());

        let r = rig(RecoveryMode::Adapter);
        assert_eq!(r.gate.recover(about(Problem::ControllerDeaf), |_| async { true }).await, Outcome::StillBad);
        assert_eq!(r.ran(), [Step::CycleAdapter]);
        let lost = about(Problem::LightUnreachable);
        for _ in 0..3 {
            tokio::time::sleep(HOUR).await;
            assert_eq!(r.gate.recover_blind(lost).await, StepOutcome::Ran);
        }
        assert_eq!(r.gate.recover_blind(about(Problem::DaemonSilent)).await, StepOutcome::Disabled);
        assert_eq!(r.ran(), [Step::CycleAdapter; 4]);

        // A bluetoothd that answers nobody cannot power-cycle anything.
        let r = rig(RecoveryMode::Auto);
        assert_eq!(r.gate.recover_blind(about(Problem::DaemonSilent)).await, StepOutcome::Ran);
        assert_eq!(r.ran(), [Step::RestartDaemon]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unjudged_reset_takes_the_step_that_is_next_whoever_ran_the_last_one() {
        // Two lights are locked out together. What one of them has had tried,
        // the other need not try again.
        let r = rig(RecoveryMode::Auto);
        let since = clock::now();
        let ask = |subject| r.gate.recover_blind(Request { problem: Problem::LightUnreachable, subject, since });
        assert_eq!(ask("one").await, StepOutcome::Ran);
        assert!(matches!(ask("two").await, StepOutcome::NotDue(_)));
        tokio::time::sleep(10 * MIN).await;
        assert_eq!(ask("two").await, StepOutcome::Ran);
        assert_eq!(r.ran(), [Step::CycleAdapter, Step::RestartDaemon]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reset_costs_nothing_only_once_it_has_been_dark_for_a_while() {
        let r = rig(RecoveryMode::Auto);
        let clears = |check| async move { check == Check::Before };
        let working = r.scan.begin_session();
        r.gate.recover(about(Problem::StaleRecord), clears).await;
        tokio::time::sleep(ADAPTER_CYCLE_MIN_GAP).await;
        // The bridge starts again. For now no light is connected.
        let next = rig_with(RecoveryMode::Auto, r.history.clone(), |_| Ok(()));
        let outcome = next.gate.recover(about(Problem::StaleRecord), clears).await;
        assert!(matches!(outcome, Outcome::NotDue(_)), "{outcome:?}");
        tokio::time::sleep(DARK_AFTER).await;
        let outcome = next.gate.recover(about(Problem::StaleRecord), clears).await;
        assert!(matches!(outcome, Outcome::Cleared(_)), "{outcome:?}");
        drop(working);

        // Something that is no light of ours would be dropped too.
        let (light, keyboard) = ([1; 6], [2; 6]);
        let links = Arc::new(KernelLinks::new(vec![light]));
        let gate = Recovery::new(RecoveryMode::Auto, "hci0".into(), Default::default(), ScanCoordinator::new(), links.clone());
        tokio::time::sleep(HOUR).await;
        for (addr, dark_for) in [(light, HOUR), (keyboard, Duration::ZERO)] {
            links.store(clock::now(), vec![crate::hci::KernelConn { addr, handle: 1, state: 1 }]);
            assert_eq!(gate.dark_for(clock::now()), dark_for);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_that_cannot_run_is_not_one_that_did_not_help() {
        let broken = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let b = broken.clone();
        let r = rig_with(RecoveryMode::Adapter, SharedHistory::default(), move |_| {
            anyhow::ensure!(!b.load(Ordering::SeqCst), "the power-on was refused");
            Ok(())
        });
        let began = clock::now();
        let ask = || Request { problem: Problem::StaleRecord, subject: "TL21C", since: began };
        assert_eq!(r.gate.recover(ask(), |_| async { true }).await, Outcome::CouldNotRun);
        assert_eq!(r.gate.recent_resets()[0].result, ResetResult::Failed);
        // Asked again: it says when the next try is due, and that one runs.
        let Outcome::NotDue(wait) = r.gate.recover(ask(), |_| async { true }).await else { panic!("not due yet") };
        tokio::time::sleep(wait).await;
        broken.store(false, Ordering::SeqCst);
        let cleared = r.gate.recover(ask(), |check| async move { check == Check::Before }).await;
        assert_eq!(cleared, Outcome::Cleared(Step::CycleAdapter));

        // In `auto` the restart is still tried when the cycle cannot run.
        let r = rig_with(RecoveryMode::Auto, SharedHistory::default(), |step| {
            anyhow::ensure!(step != Step::CycleAdapter, "refused");
            Ok(())
        });
        assert_eq!(r.gate.recover(ask(), |_| async { true }).await, Outcome::StillBad);
        assert_eq!(r.ran(), [Step::CycleAdapter, Step::RestartDaemon]);
    }

    #[tokio::test(start_paused = true)]
    async fn every_kind_of_request_draws_on_the_same_budget() {
        let r = rig(RecoveryMode::Adapter);
        let _working = r.scan.begin_session();
        let clears = |check| async move { check == Check::Before };
        assert_eq!(
            r.gate.recover(about(Problem::StaleRecord), clears).await,
            Outcome::Cleared(Step::CycleAdapter)
        );
        assert_eq!(r.gate.recent_resets()[0].dropped, 1);
        tokio::time::sleep(5 * MIN).await;
        for problem in [
            Problem::ScanBlocked,
            Problem::ControllerStalled,
            Problem::ControllerDeaf,
            Problem::DiscoveryStuck,
            Problem::KernelStuck,
        ] {
            let outcome = r.gate.recover(about(problem), |_| async { true }).await;
            assert!(matches!(outcome, Outcome::NotDue(_)), "{problem}: {outcome:?}");
        }
        let blind = r.gate.recover_blind(about(Problem::LightUnreachable)).await;
        assert!(matches!(blind, StepOutcome::NotDue(_)), "{blind:?}");
        assert_eq!(r.ran().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn no_mix_of_complaints_drops_the_lights_more_than_fifteen_times_a_day() {
        // Every check that lights still work under asks every ten seconds for
        // three days, each claims the reset helped, and the lights are back
        // every time.
        let r = rig(RecoveryMode::Auto);
        let _working = r.scan.begin_session();
        let problems = [
            Problem::StaleRecord,
            Problem::ScanBlocked,
            Problem::ControllerDeaf,
            Problem::DiscoveryStuck,
            Problem::KernelStuck,
        ];
        let started = clock::now();
        let mut asked = 0usize;
        while clock::now() - started < 72 * HOUR {
            let problem = problems[asked % problems.len()];
            r.gate.recover(about(problem), |check| async move { check == Check::Before }).await;
            r.gate.recover_blind(about(Problem::LightUnreachable)).await;
            asked += 1;
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        let last_day = r.gate.recent_resets().len();
        assert!((1..=15).contains(&last_day), "{last_day} resets in the last day");
        assert!(r.ran().len() <= 45, "{} resets in three days", r.ran().len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dark_fleet_gets_its_reset_every_time_it_helps() {
        // The controller goes deaf every five minutes and a reset cures it
        // every time. No light is connected, so there is nothing to spare.
        let r = rig(RecoveryMode::Auto);
        for _ in 0..50 {
            let cured = r.gate.recover(about(Problem::ControllerDeaf), |c| async move { c == Check::Before }).await;
            assert!(matches!(cured, Outcome::Cleared(_)), "{cured:?}");
            tokio::time::sleep(5 * MIN).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stall_does_not_wait_for_what_other_resets_have_cost() {
        // One light's trouble has used up the day's budget. Then the controller
        // stalls: the lights still count as connected, and none of them works.
        let r = rig(RecoveryMode::Auto);
        let _connected = r.scan.begin_session();
        let clears = |check| async move { check == Check::Before };
        while r.gate.recent_resets().len() < 6 {
            r.gate.recover(about(Problem::StaleRecord), clears).await;
            tokio::time::sleep(MIN).await;
        }
        tokio::time::sleep(10 * MIN).await;
        let outcome = r.gate.recover(about(Problem::StaleRecord), clears).await;
        assert!(matches!(outcome, Outcome::NotDue(wait) if wait > HOUR), "{outcome:?}");
        let outcome = r.gate.recover(about(Problem::ControllerStalled), clears).await;
        assert_eq!(outcome, Outcome::Cleared(Step::CycleAdapter));
    }

    #[tokio::test(start_paused = true)]
    async fn requests_take_turns_and_a_later_one_looks_again_first() {
        // Two lights' records go stale together. The first one's power-cycle
        // clears both, so the second runs nothing.
        let r = rig(RecoveryMode::Auto);
        let stale = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let ask = |gate: Arc<Recovery>, stale: Arc<std::sync::atomic::AtomicBool>| async move {
            let still = |check: Check| {
                if check != Check::Before {
                    stale.store(false, Ordering::SeqCst);
                }
                let now = stale.load(Ordering::SeqCst);
                async move { now }
            };
            gate.recover(about(Problem::StaleRecord), still).await
        };
        let (a, b) = tokio::join!(ask(r.gate.clone(), stale.clone()), ask(r.gate.clone(), stale.clone()));
        assert_eq!((a, b), (Outcome::Cleared(Step::CycleAdapter), Outcome::AlreadyClear));
        assert_eq!(r.ran(), [Step::CycleAdapter]);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_reset_while_a_light_gets_new_firmware() {
        let r = rig(RecoveryMode::Auto);
        let (one, other) = (r.gate.truce(), r.gate.truce());
        for problem in [Problem::StaleRecord, Problem::ControllerDeaf, Problem::ControllerStalled] {
            let outcome = r.gate.recover(about(problem), |_| async { true }).await;
            assert_eq!(outcome, Outcome::NotDue(ASK_WITHIN), "{problem:?}");
        }
        let blind = r.gate.recover_blind(about(Problem::LightUnreachable)).await;
        assert_eq!(blind, StepOutcome::NotDue(ASK_WITHIN));
        drop(one);
        assert_eq!(r.gate.recover(about(Problem::ControllerDeaf), |_| async { true }).await, Outcome::NotDue(ASK_WITHIN));
        assert_eq!(r.ran(), []);
        drop(other);
        r.gate.recover(about(Problem::ControllerDeaf), |_| async { true }).await;
        assert!(!r.ran().is_empty(), "and then it is due as ever");
    }

    #[tokio::test(start_paused = true)]
    async fn a_manual_reset_ignores_the_budget_but_not_a_running_one() {
        // Allowed with recovery off, and right after an automatic one's gap.
        let r = rig(RecoveryMode::Off);
        assert_eq!(r.gate.reset_now("web page").await, ManualReset::Ran);
        assert_eq!(r.gate.reset_now("web page").await, ManualReset::TooSoon(MANUAL_MIN_GAP));
        tokio::time::sleep(MANUAL_MIN_GAP).await;
        assert_eq!(r.gate.reset_now("web page").await, ManualReset::Ran);
        let seen = r.gate.recent_resets();
        assert_eq!(seen.len(), 2);
        assert_eq!((seen[0].problem, seen[0].result), (Problem::Requested, ResetResult::Done));

        // The automatic ones keep their distance from it.
        let auto = rig_with(RecoveryMode::Auto, r.history.clone(), |_| Ok(()));
        tokio::time::sleep(SETTLE).await;
        let outcome = auto.gate.recover(about(Problem::StaleRecord), |_| async { true }).await;
        assert_eq!(outcome, Outcome::NotDue(ADAPTER_CYCLE_MIN_GAP - SETTLE));

        // While one is running or being judged, the answer is "busy", at once,
        // and the list can still be read.
        tokio::time::sleep(HOUR).await;
        let gate = auto.gate.clone();
        let running = tokio::spawn(async move { gate.recover(about(Problem::ControllerDeaf), |_| async { true }).await });
        tokio::time::sleep(SETTLE).await;
        assert!(auto.gate.is_busy());
        assert_eq!(auto.gate.reset_now("web page").await, ManualReset::Busy);
        assert_eq!(auto.gate.recent_resets().last().unwrap().result, ResetResult::Running);
        assert_eq!(running.await.unwrap(), Outcome::StillBad);
        assert!(!auto.gate.is_busy());

        // A failure is reported in words.
        let broken = rig_with(RecoveryMode::Auto, SharedHistory::default(), |_| anyhow::bail!("no bus"));
        assert_eq!(broken.gate.reset_now("web page").await, ManualReset::Failed("no bus".into()));
        // And off Linux there is nothing to run.
        let none = Recovery { supported: false, ..Recovery::new(RecoveryMode::Auto, "x".into(), Default::default(), ScanCoordinator::new(), Default::default()) };
        assert_eq!(none.reset_now("web page").await, ManualReset::Unsupported);
    }

    #[tokio::test(start_paused = true)]
    async fn the_budget_outlives_a_restart_of_the_bridge_and_not_the_day() {
        // Each run builds its own gate; the history is the process's.
        let history = SharedHistory::default();
        let clears = |check| async move { check == Check::Before };
        let first = rig_with(RecoveryMode::Adapter, history.clone(), |_| Ok(()));
        let _working = first.scan.begin_session();
        first.gate.recover(about(Problem::StaleRecord), clears).await;
        let next = rig_with(RecoveryMode::Adapter, history.clone(), |_| Ok(()));
        let _working = next.scan.begin_session();
        let outcome = next.gate.recover(about(Problem::ScanBlocked), |_| async { true }).await;
        assert!(matches!(outcome, Outcome::NotDue(_)), "{outcome:?}");
        tokio::time::sleep(BUDGET_WINDOW).await;
        assert!(next.gate.recent_resets().is_empty(), "forgotten after a day");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reset_cut_off_by_a_restart_is_not_left_running() {
        let r = rig(RecoveryMode::Auto);
        let gate = r.gate.clone();
        let task = tokio::spawn(async move { gate.recover(about(Problem::ControllerDeaf), |_| async { true }).await });
        tokio::time::sleep(SETTLE).await;
        assert_eq!(r.gate.recent_resets()[0].result, ResetResult::Running);
        task.abort();
        let _ = task.await;
        assert_eq!(r.gate.recent_resets()[0].result, ResetResult::Done);
        // And the turn is free again.
        assert_ne!(r.gate.reset_now("web page").await, ManualReset::Busy);
    }

    #[tokio::test(start_paused = true)]
    async fn others_wait_for_the_end_of_a_step_and_no_longer() {
        let sec = Duration::from_secs(1);
        let history = SharedHistory::default();
        let new = |history: &SharedHistory| {
            Recovery::new(RecoveryMode::Adapter, "hci0".into(), history.clone(), ScanCoordinator::new(), Default::default())
                .carrying_out(|_| Ok(()))
                .taking(5 * sec)
        };
        let gate = Arc::new(new(&history));
        assert!(!gate.step_over().await, "there is none");
        let asked = gate.clone();
        let running = tokio::spawn(async move { asked.recover(about(Problem::ControllerDeaf), |_| async { true }).await });
        tokio::time::sleep(sec).await;
        let began = clock::now();
        assert!(gate.step_over().await);
        assert_eq!(clock::now() - began, 4 * sec);
        // Seeing whether it helped takes scans and connections.
        assert!(gate.is_busy() && !gate.step_over().await);
        assert_eq!(running.await.unwrap(), Outcome::StillBad);

        // One that is cut off with its run is over when it is over, and until then
        // the next run waits too.
        let held = Stepping::begin(&history);
        let next = Arc::new(new(&history));
        let waits = |gate: &Arc<Recovery>| {
            let gate = gate.clone();
            tokio::spawn(async move { gate.step_over().await })
        };
        let waiting = waits(&next);
        tokio::time::sleep(60 * sec).await;
        assert!(!waiting.is_finished());
        drop(held);
        assert!(waiting.await.unwrap());

        // One that hangs, in the kernel say, holds nobody up for good.
        let _hung = Stepping::begin(&history);
        let waiting = waits(&next);
        tokio::time::sleep(STEP_AT_MOST - sec).await;
        assert!(!waiting.is_finished());
        tokio::time::sleep(2 * sec).await;
        assert!(waiting.is_finished() && waiting.await.unwrap());
        assert!(!next.step_over().await);
        // Nor does it hide the next one.
        let held = Stepping::begin(&history);
        let waiting = waits(&next);
        tokio::time::sleep(sec).await;
        assert!(!waiting.is_finished());
        drop(held);
        tokio::time::sleep(sec).await;
        assert!(waiting.is_finished() && !next.step_over().await);
    }

    #[test]
    fn leaving_waits_for_a_step_in_progress_but_not_for_ever() {
        assert!(wait_for_step(Duration::ZERO), "nothing is running");
        let busy = InProgress::begin();
        assert!(!wait_for_step(Duration::from_millis(60)));
        let done = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(busy);
        });
        assert!(wait_for_step(Duration::from_secs(10)));
        done.join().unwrap();
    }

    #[test]
    fn a_step_gets_the_time_its_problem_takes_to_clear() {
        for quick in [Problem::StaleRecord, Problem::ScanBlocked] {
            assert_eq!(quick.settle_limit(), SETTLE, "{quick}");
        }
        // A light that is only just closing its link must not read as stuck.
        assert!(Problem::KernelStuck.settle_limit() > Duration::from_secs(32));
        // Longer than the slowest measured reconnect after a power-cycle
        // (49 s): going further too early restarts bluetoothd for nothing.
        for slow in [Problem::ControllerStalled, Problem::ControllerDeaf, Problem::DiscoveryStuck] {
            assert!(slow.settle_limit() > Duration::from_secs(49), "{slow}");
        }
    }

    /// The kernel does whatever the number names, so a wrong one would do
    /// something else to the adapter, silently. `_IOW('H', 202, int)`.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_device_down_ioctl_is_the_kernels() {
        let iow = |nr: libc::c_ulong| -> libc::c_ulong { (1 << 30) | (4 << 16) | (libc::c_ulong::from(b'H') << 8) | nr };
        assert_eq!(platform::HCIDEVDOWN, iow(202));
    }

    #[test]
    fn adapter_object_path_accepts_hci_ids_only() {
        assert_eq!(adapter_object_path("hci0").unwrap(), "/org/bluez/hci0");
        assert_eq!(adapter_object_path("hci12").unwrap(), "/org/bluez/hci12");
        for bad in ["", "hci0/../hci1", "hci 0", "hci0 (usb:v1D6B)", "../"] {
            assert!(adapter_object_path(bad).is_err(), "{bad:?} must be rejected");
        }
    }
}
