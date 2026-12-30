//! `run`: puts the pieces together and keeps them going.
//!
//! ```text
//! ArtNet UDP → parse → merge → map to each light's channels → Desired
//!                                                               ↓ (newest wins)
//!                              failsafe ───────────→   light's task → BLE
//! ```
//!
//! One task per light (`light.rs`), one that scans for missing ones
//! (`scan.rs`), the failsafe, the ArtNet listener, and a few that watch the
//! Bluetooth stack. None of them ever ends on its own; if one does, or the
//! platform's BLE session stops working, [`run`] takes everything down and
//! builds it up again after a pause. In-process, so a bridge started by hand
//! gets that too, not only the packaged service.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use btleplug::platform::{Adapter, Manager};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, error, info, warn};

use crate::config::{self, normalize_mac, parse_mac, Config, FailsafeMode, LightCfg};
use crate::control::{Control, Handle, Mailbox, Order};
use crate::desired::{Desired, Wanted};
use crate::light::{self, LightActor};
use crate::links::{self, KernelLinks};
use crate::logging::one_line;
use crate::merge::{self, Cause, SharedMerger};
use crate::outage::Outages;
use crate::profile::{extract_slice, map_dmx, CctRange, Profile};
use crate::recovery::{Problem, Recovery, RecoveryMode, Request, SharedHistory, StepOutcome};
use crate::scan::{self, ScanCoordinator};
use crate::status::{Phase, Status, Tone};
use crate::{ble, clock, controller, hci, leftover, sdnotify, shutdown, web};

/// How often the service status line (`systemctl status`) is refreshed.
const STATUS_EVERY: Duration = Duration::from_secs(5);
/// How long a session waits for the console's first packet before it sends the
/// state the light started from (see `light.rs`). An Art-Net source repeats an
/// unchanged packet every 4 s at the latest.
pub const PACKET_GRACE: Duration = Duration::from_secs(4);

/// The log label for each configured light, in config order: its name, or its
/// MAC if it has none. Two lights may share a name (`add` takes it from the
/// model catalog), and every log line about a light carries only the label, so
/// those get the end of their MAC added, or all of it if that is the same too.
fn light_labels(lights: &[LightCfg]) -> Vec<String> {
    fn tally(labels: &[String]) -> HashMap<&str, usize> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for l in labels {
            *counts.entry(l.as_str()).or_default() += 1;
        }
        counts
    }
    // Two octets, e.g. `EE:FF`. Built from the parsed bytes rather than by
    // slicing the string, so an unparsable MAC can't panic on a char boundary.
    fn short(mac: &str) -> String {
        match parse_mac(mac) {
            Ok(b) => format!("{:02X}:{:02X}", b[4], b[5]),
            Err(_) => mac.to_string(),
        }
    }

    let base: Vec<String> = lights
        .iter()
        .map(|l| {
            l.name
                .as_deref()
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| normalize_mac(&l.mac))
        })
        .collect();

    let counts = tally(&base);
    let once: Vec<String> = base
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if counts[b.as_str()] > 1 {
                format!("{b} ({})", short(&lights[i].mac))
            } else {
                b.clone()
            }
        })
        .collect();

    // Anything STILL duplicated shared its last two octets too — spell the MAC out.
    let counts = tally(&once);
    once.iter()
        .enumerate()
        .map(|(i, l)| {
            if counts[l.as_str()] > 1 {
                format!("{} ({})", base[i], normalize_mac(&lights[i].mac))
            } else {
                l.clone()
            }
        })
        .collect()
}

/// Where one light sits in its universe, and what it should be showing.
struct Sink {
    label: String,
    address: u16,
    profile: Profile,
    cct: CctRange,
    desired: Arc<Desired>,
    mac: String,
    /// Told the values the light is given, for the web page.
    status: Arc<Status>,
    /// Its channels are past the end of the data that arrives. Logged when that
    /// starts and when it ends: a wrong address looks just like a dead light.
    starved: AtomicBool,
}

impl Sink {
    /// Map this light's channels out of a merged universe.
    fn dispatch(&self, data: &[u8], cause: Cause) {
        let count = self.profile.channel_count();
        let Some(slice) = extract_slice(data, self.address, count) else {
            if !self.starved.swap(true, Ordering::Relaxed) {
                warn!(
                    light = %self.label,
                    channels = %format!("{}-{}", self.address, self.address + count - 1),
                    received = data.len(),
                    "light's DMX channels are past the end of the received data — it will hold its last \
                     state (check the light's `address` or the console's universe size)"
                );
            }
            return;
        };
        if self.starved.swap(false, Ordering::Relaxed) {
            info!(light = %self.label, "DMX data now covers this light's channels again");
        }
        self.status.dmx(&self.mac, slice);
        let state = map_dmx(self.profile, slice, self.cct);
        match cause {
            Cause::Packet { .. } => self.desired.from_packet(state),
            Cause::SourceLost => self.desired.without_packet(state),
        }
    }
}

/// How [`run`] behaves at its first start.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// With no Bluetooth adapter at the first start, wait for one to appear
    /// instead of failing. Off for an interactive run, where "no adapter" is
    /// an answer the user needs at once; on for the packaged service, which
    /// can start before the adapter exists — a USB-over-network dongle (the
    /// SEH box on the test rig) attaches some seconds after boot.
    pub wait_for_adapter: bool,
    /// The file the config came from: where the web page's changes go, and what
    /// is read again when it asks for a restart. `None`: it can do neither.
    pub config_path: Option<PathBuf>,
}

/// What outlives an internal restart of the bridge.
#[derive(Default)]
struct Kept {
    /// What each light should be showing, by MAC, so a restart changes nothing
    /// in the room.
    wanted: HashMap<[u8; 6], Wanted>,
    /// The resets that ran and the outages they ran for: a restart must not
    /// hand out new ones.
    resets: SharedHistory,
    outages: Outages,
    /// Lights taken out of the config, whose links the next run lets go.
    released: Vec<String>,
    /// What each console last sent, and the `[artnet]` section that is for.
    merger: Option<(config::ArtNet, SharedMerger)>,
}

impl Kept {
    /// The merger to go on with: the last run's, or `new` if the inputs are not
    /// the same any more.
    fn merger(&mut self, artnet: &config::ArtNet, new: SharedMerger) -> SharedMerger {
        match &self.merger {
            Some((last, merger)) if last == artnet => merger.clone(),
            _ => self.merger.insert((artnet.clone(), new)).1.clone(),
        }
    }
}

/// The web page's view of the bridge, and its way in. They outlive every run
/// too: a bridge that waits, or fails, is what the page is for.
struct Page {
    status: Arc<Status>,
    control: Arc<Control>,
    /// The server, once it runs.
    server: Option<Abort>,
}

/// Aborts its task when dropped.
struct Abort(tokio::task::AbortHandle);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Page {
    fn new(cfg: &Config, path: Option<PathBuf>, resets: SharedHistory) -> Self {
        let status = Arc::new(Status::new(clock::now(), resets));
        let control = Control::new(path, status.clone(), cfg.web.clone());
        let page = Self { status, control, server: None };
        page.show_lights(cfg);
        page
    }

    fn show_lights(&self, cfg: &Config) {
        let lights: Vec<_> = cfg.lights.iter().cloned().zip(light_labels(&cfg.lights)).collect();
        self.status.set_lights(&lights, clock::now());
    }

    /// Serve the page from now on.
    fn open(&mut self) {
        if self.server.is_none() {
            let task = tokio::spawn(serve_page(self.status.clone(), self.control.clone()));
            self.server = Some(Abort(task.abort_handle()));
        }
    }

    fn phase(&self, phase: Phase) {
        self.status.set_phase(phase, clock::now());
    }

    fn event(&self, tone: Tone, subject: &str, kind: &'static str, text: &str) {
        self.status.event(tone, subject, kind, text, clock::now());
    }
}

/// Serve the web page until aborted. It has no business ending, so if it does it
/// is started again; the lights carry on regardless.
async fn serve_page(status: Arc<Status>, control: Arc<Control>) {
    loop {
        let served = tokio::spawn(web::serve(web::App::new(status.clone(), control.clone()), control.web_settings()));
        // Aborted with this task, not left behind.
        let _abort = Abort(served.abort_handle());
        let how = served.await;
        error!(
            ended = ?how.err().map(|e| e.to_string()),
            "the web page's server stopped — starting it again; the lights are not affected"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Take over the config an order brings. A light that is gone from it takes its
/// state with it; one that comes back later starts afresh.
fn follow(order: Order, cfg: &mut Config, kept: &mut Kept, page: &Page) {
    info!(reason = %order.why, lights = order.cfg.lights.len(), "starting over with the config as it is now");
    let logging = |c: &Config| toml::to_string(&c.logging).unwrap_or_default();
    if logging(&order.cfg) != logging(cfg) {
        warn!("[logging] has changed too, but only a restart of the whole program applies that");
    }
    let released = cfg.lights.iter().map(|l| normalize_mac(&l.mac));
    kept.released.extend(released);
    *cfg = order.cfg;
    let ours = |mac: &[u8; 6]| cfg.lights.iter().any(|l| parse_mac(&l.mac).is_ok_and(|m| m == *mac));
    kept.wanted.retain(|mac, _| ours(mac));
    kept.outages.lock().unwrap_or_else(|p| p.into_inner()).retain(|mac, _| ours(mac));
    kept.released.retain(|mac| !parse_mac(mac).is_ok_and(|m| ours(&m)));
    page.show_lights(cfg);
}

/// How a run ended.
enum Ended {
    /// Ctrl-C or SIGTERM.
    Stopped,
    Failed(anyhow::Error),
    /// The web page changed the config, or asked for a restart.
    Ordered(Box<Order>),
}

/// Why the wait for an adapter is over.
enum Waited {
    Adapter,
    Stop,
    Ordered(Box<Order>),
}

/// Run the bridge until Ctrl-C or SIGTERM.
///
/// If the FIRST start fails, that is the user's to fix (a bad config, a port in
/// use, no adapter) and is returned, except that
/// [`RunOptions::wait_for_adapter`] waits for an adapter. After that it never
/// gives up: whatever fails is logged, and everything is started again after a
/// pause ([`RestartPolicy`]).
pub async fn run(mut cfg: Config, opts: RunOptions) -> Result<()> {
    // Everything below relies on what this checks, and `run` is public.
    cfg.validate().context("invalid bridge configuration")?;
    // From here on a stop request is noted whenever it comes.
    shutdown::listen();

    let mut stack = ble::BleStack::new();
    let mut policy = RestartPolicy::default();
    let mut kept = Kept::default();
    let mut page = Page::new(&cfg, opts.config_path, kept.resets.clone());
    let mut attempt: u32 = 0;
    // Since the start, or the last failure. A change made on the web page starts a
    // new run too, but counting from there would make failures hours apart look
    // like a crash loop.
    let mut well_since = clock::now();
    // The config changed while waiting for an adapter: looking for one again is no
    // new failure.
    let mut changed_while_waiting = false;
    loop {
        attempt += 1;
        let started = tokio::select! {
            started = start(&cfg, &mut stack, attempt, &mut kept, &page) => started,
            signal = shutdown::requested() => {
                info!("{signal} received while starting — exiting");
                return Ok(());
            }
        };
        let e = match started {
            Ok(mut running) => {
                sdnotify::ready();
                page.open();
                kept.released.clear();
                let ended = running.serve(&page.control).await;
                kept.wanted = running.wanted();
                page.control.set_handle(None);
                page.phase(match &ended {
                    Ended::Failed(e) => Phase::Failed(one_line(e)),
                    Ended::Stopped | Ended::Ordered(_) => Phase::Restarting,
                });
                running.shutdown().await;
                match ended {
                    Ended::Stopped => return Ok(()),
                    Ended::Failed(e) => e,
                    Ended::Ordered(order) => {
                        follow(*order, &mut cfg, &mut kept, &page);
                        continue;
                    }
                }
            }
            Err(e) if attempt == 1 && !(opts.wait_for_adapter && ble::is_no_adapter(&e)) => return Err(e),
            Err(e) if attempt == 1 => e,
            Err(e) => e.context("bridge restart failed"),
        };
        // Whatever it was, start over on a new platform session. A dead one is
        // never repaired by itself, and does not always say that it is dead.
        stack.rebuild();
        let error = one_line(&e);
        if ble::is_no_adapter(&e) {
            // For a service that starts before its adapter is there, waiting is
            // the normal thing.
            let news = !std::mem::take(&mut changed_while_waiting);
            if !news {
                debug!(error = %error, "still no usable Bluetooth adapter");
            } else if attempt == 1 {
                warn!(error = %error, "no usable Bluetooth adapter yet — waiting for one to appear");
            } else {
                error!(error = %error, attempt, "bridge failed — no usable Bluetooth adapter; waiting for one to appear");
            }
            page.open();
            page.phase(Phase::NoAdapter);
            if news && attempt > 1 {
                page.event(Tone::Bad, "bluetooth", "adapter", "the adapter is gone");
            }
            match wait_for_adapter(&mut stack, &cfg, &kept, &page.control).await {
                Waited::Stop => return Ok(()),
                Waited::Adapter => page.event(Tone::Plain, "bluetooth", "adapter", "the adapter is there"),
                Waited::Ordered(order) => {
                    follow(*order, &mut cfg, &mut kept, &page);
                    changed_while_waiting = true;
                }
            }
            well_since = clock::now();
            continue;
        }
        let delay = policy.next_delay(clock::now().saturating_duration_since(well_since));
        error!(error = %error, attempt, retry_in_secs = delay.as_secs(), "bridge failed — restarting");
        sdnotify::status(&format!("restarting in {} s after a failure: {error}", delay.as_secs()));
        page.phase(Phase::Failed(error.clone()));
        page.event(Tone::Bad, "bridge", "failed", &format!("failed: {error}"));
        tokio::select! {
            go = pause(delay, "to restart") => if !go { return Ok(()) },
            // Somebody has changed the config, or wants it tried now.
            order = page.control.ordered() => follow(order, &mut cfg, &mut kept, &page),
        }
        well_since = clock::now();
    }
}

/// Sleep, unless a stop is requested first: then say so and return `false`.
async fn pause(delay: Duration, waiting: &str) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        signal = shutdown::requested() => {
            info!("{signal} received while waiting {waiting} — exiting");
            sdnotify::stopping();
            false
        }
    }
}

/// When to retry after a failure: [`RestartPolicy::MIN_DELAY`], doubling per
/// consecutive failure up to [`RestartPolicy::MAX_DELAY`], and back to the
/// minimum once a run has lasted [`RestartPolicy::HEALTHY_RUN`] (a bridge that
/// ran for an hour and then died is not in a crash loop). Pure, so the schedule
/// is pinned by a test.
#[derive(Debug, Default)]
pub struct RestartPolicy {
    consecutive: u32,
}

impl RestartPolicy {
    pub const MIN_DELAY: Duration = Duration::from_secs(5);
    pub const MAX_DELAY: Duration = Duration::from_secs(300);
    pub const HEALTHY_RUN: Duration = Duration::from_secs(600);

    /// The delay before the next attempt, given how long the last run lasted.
    pub fn next_delay(&mut self, last_run: Duration) -> Duration {
        if last_run >= Self::HEALTHY_RUN {
            self.consecutive = 0;
        }
        self.consecutive = self.consecutive.saturating_add(1);
        let factor = 1u32.checked_shl(self.consecutive - 1).unwrap_or(u32::MAX);
        Self::MIN_DELAY.saturating_mul(factor).min(Self::MAX_DELAY)
    }
}

/// While no adapter is usable: how often to look for one, how often to say so,
/// and after how many failed looks to do it on a new platform session.
const ADAPTER_POLL: Duration = Duration::from_secs(5);
const ADAPTER_WAIT_REPORT: Duration = Duration::from_secs(60);
const ADAPTER_POLLS_PER_SESSION: u32 = 6;
/// How long bluetoothd may leave every such look unanswered before it is
/// restarted. One that has crashed is not silent: the bus starts a new one, or
/// says that there is none.
const DAEMON_SILENT_AFTER: Duration = Duration::from_secs(60);

/// Wait until the platform lists the configured adapter, a stop is requested, or
/// the config changes.
async fn wait_for_adapter(stack: &mut ble::BleStack, cfg: &Config, kept: &Kept, control: &Control) -> Waited {
    // For systemd this is up: the bridge is doing exactly what it should.
    sdnotify::ready();
    sdnotify::status("waiting for a Bluetooth adapter — no light is being driven");
    let since = clock::now();
    let waited = || clock::now().saturating_duration_since(since);
    let mut next_report = ADAPTER_WAIT_REPORT;
    let mut failed: u32 = 0;
    let mut silent_from: Option<Instant> = None;
    let recovery = Recovery::new(
        RecoveryMode::parse(&cfg.ble.stale_link_recovery).expect("validated stale_link_recovery"),
        cfg.ble.adapter.clone(),
        kept.resets.clone(),
        ScanCoordinator::new(),
        Arc::default(),
    );
    loop {
        tokio::select! {
            go = pause(ADAPTER_POLL, "for a Bluetooth adapter") => if !go { return Waited::Stop },
            order = control.ordered() => return Waited::Ordered(Box::new(order)),
        }
        let began = clock::now();
        let looked = tokio::select! {
            looked = stack.has_adapter(&cfg.ble.adapter) => looked,
            signal = shutdown::requested() => {
                info!("{signal} received while waiting for a Bluetooth adapter — exiting");
                sdnotify::stopping();
                return Waited::Stop;
            }
        };
        silent_from = match &looked {
            Err(e) if ble::is_silence(e) => silent_from.or(Some(began)),
            _ => None,
        };
        match looked {
            Ok(true) => {
                info!(waited_secs = waited().as_secs(), "the Bluetooth adapter is present — restarting the bridge");
                return Waited::Adapter;
            }
            Ok(false) => failed = 0,
            // bluetoothd is down, or this session is dead. The two look alike,
            // so now and then try a new one.
            Err(e) => {
                failed += 1;
                debug!(error = %one_line(&e), failed, "cannot list the Bluetooth adapters");
                if failed.is_multiple_of(ADAPTER_POLLS_PER_SESSION) || ble::is_bus_poisoned(&e) {
                    stack.rebuild();
                }
            }
        }
        if let Some(since) = silent_from.filter(|t| clock::now().saturating_duration_since(*t) >= DAEMON_SILENT_AFTER) {
            let request = Request { problem: Problem::DaemonSilent, subject: "bluetoothd", since };
            if recovery.recover_blind(request).await == StepOutcome::Ran {
                stack.rebuild();
            }
        }
        if waited() >= next_report {
            next_report += ADAPTER_WAIT_REPORT;
            let why = if silent_from.is_some() { "bluetoothd does not answer" } else { "none is usable" };
            warn!(
                waited_secs = waited().as_secs(), why,
                "still waiting for a Bluetooth adapter — no light is being driven"
            );
        }
    }
}

/// Why a supervised background task ended: `reason` is set when it ended on
/// purpose (the stack watchdog giving up on the BLE session), `None` when it
/// simply returned or panicked — which for these forever-loops is a bug.
#[derive(Debug)]
struct BackgroundExit {
    task: &'static str,
    reason: Option<String>,
}

/// Run a task that must never end; if it does, the run is over. Never detached:
/// a scanner or a failsafe that died unseen would leave the bridge looking fine.
fn forever(tasks: &mut JoinSet<BackgroundExit>, task: &'static str, work: impl Future<Output = ()> + Send + 'static) {
    tasks.spawn(async move {
        work.await;
        BackgroundExit { task, reason: None }
    });
}

/// A started bridge and every task it owns.
struct Running {
    actors: JoinSet<String>,
    background: JoinSet<BackgroundExit>,
    listener: JoinHandle<Result<()>>,
    /// The listener has ended and been joined; it must not be polled again.
    listener_done: bool,
    failsafe_mode: String,
    /// What each light should be showing, by MAC.
    lights: Vec<([u8; 6], Arc<Desired>)>,
    /// `None` only in a test.
    adapter: Option<Adapter>,
}

impl Running {
    /// What every light should be showing, for the next run.
    fn wanted(&self) -> HashMap<[u8; 6], Wanted> {
        self.lights.iter().map(|(mac, desired)| (*mac, desired.wanted())).collect()
    }

    /// Serve until a stop is requested, a task ends, or there is an order to start
    /// over.
    async fn serve(&mut self, control: &Control) -> Ended {
        tokio::select! {
            order = control.ordered() => Ended::Ordered(Box::new(order)),
            Some(ended) = self.actors.join_next() => Ended::Failed(match ended {
                Ok(light) => anyhow::anyhow!("light actor for {light} exited unexpectedly"),
                Err(e) => anyhow::Error::from(e).context("a light actor panicked"),
            }),
            Some(ended) = self.background.join_next() => Ended::Failed(match ended {
                Ok(BackgroundExit { task, reason: Some(reason) }) => anyhow::anyhow!("{task}: {reason}"),
                Ok(BackgroundExit { task, reason: None }) => anyhow::anyhow!("{task} task exited unexpectedly"),
                Err(e) => anyhow::Error::from(e).context("a background task panicked"),
            }),
            signal = shutdown::requested() => {
                info!("{signal} received — shutting down");
                info!("shutdown: failsafe = {} (lights keep their last commanded state)", self.failsafe_mode);
                sdnotify::stopping();
                Ended::Stopped
            }
            ended = &mut self.listener => {
                self.listener_done = true;
                Ended::Failed(match ended {
                    Ok(Ok(())) => anyhow::anyhow!("ArtNet listener ended unexpectedly"),
                    Ok(Err(e)) => e.context("ArtNet listener failed"),
                    Err(e) => anyhow::Error::from(e).context("ArtNet listener task panicked"),
                })
            }
        }
    }

    /// Take everything down and wait until it is gone. The listener first: a
    /// restart binds the same sockets.
    async fn shutdown(mut self) {
        if !self.listener_done {
            self.listener.abort();
            let _ = (&mut self.listener).await;
        }
        self.actors.shutdown().await;
        self.background.shutdown().await;
        if let Some(adapter) = &self.adapter {
            ble::end_scan(adapter).await;
        }
    }
}

/// The adapter this run is using, for the stack watchdog's presence check.
struct AdapterWatch {
    manager: Manager,
    adapter: Adapter,
    /// The platform's id for it (`hci0`).
    id: String,
}

/// Watch what no light can judge by itself: whether the platform's BLE session
/// still works for anyone ([`ble::stack_verdict`]), and whether the adapter is
/// still there. A USB dongle the kernel resets comes back under another name,
/// and calls to the old one go on succeeding with nothing in them. Returns why
/// the bridge has to start over, the moment it does.
async fn stack_watchdog(watch: AdapterWatch) -> String {
    let mut tick = interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut gone = ble::GoneTracker::default();
    loop {
        tick.tick().await;
        match ble::stack_verdict() {
            ble::StackVerdict::Healthy => {}
            ble::StackVerdict::Poisoned => {
                return "the D-Bus daemon refuses this BLE session (its pending-reply limit was reached)".into();
            }
            ble::StackVerdict::Dead { failing_for } => {
                return format!("no BLE call has succeeded for {} s", failing_for.as_secs());
            }
        }
        let presence = ble::adapter_presence(&watch.manager, &watch.adapter, &watch.id).await;
        match gone.observe(&presence, clock::now(), ble::ADAPTER_GONE_AFTER) {
            ble::GoneEdge::Steady => {
                if let ble::AdapterPresence::Unknown(why) = &presence {
                    debug!(adapter = %watch.id, reason = %why, "could not check that the Bluetooth adapter is still present");
                }
            }
            ble::GoneEdge::Vanished => warn!(
                adapter = %watch.id, restart_after_secs = ble::ADAPTER_GONE_AFTER.as_secs(),
                "the Bluetooth adapter has disappeared (unplugged, or reset by the kernel?) — the bridge \
                 starts over if it is not back soon"
            ),
            ble::GoneEdge::Returned { after } => {
                info!(adapter = %watch.id, gone_secs = after.as_secs(), "the Bluetooth adapter is back")
            }
            ble::GoneEdge::Confirmed { gone_for } => {
                return format!(
                    "the Bluetooth adapter {} has been gone for {} s (unplugged, or reset and renumbered by \
                     the kernel)",
                    watch.id,
                    gone_for.as_secs()
                );
            }
        }
    }
}

/// How often the web page's view of the lights is brought up to date.
const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(5);
/// How often each connected light's signal strength is read: often while
/// somebody has the page open, else only enough for the day's plot.
const SIGNAL_WATCHED: Duration = Duration::from_secs(10);
const SIGNAL_UNWATCHED: Duration = Duration::from_secs(300);

/// Keep the web page's view of things current: the history, the controller
/// checks' verdicts, and (Linux) the lights' signal strengths.
async fn housekeeping(status: Arc<Status>, health: Arc<controller::Health>, index: Option<u16>) {
    let mut tick = interval(HOUSEKEEPING_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut read_at: Option<Instant> = None;
    let mut readable = cfg!(target_os = "linux");
    loop {
        tick.tick().await;
        let stalled = health.stalled.load(Ordering::Relaxed);
        status.tick(clock::now());
        status.set_health(stalled, health.discovery_stuck.load(Ordering::Relaxed));
        let every = if status.watched() { SIGNAL_WATCHED } else { SIGNAL_UNWATCHED };
        // A controller that is not answering has enough to do.
        let Some(index) = index.filter(|_| readable && !stalled) else { continue };
        if read_at.is_some_and(|t| clock::now().saturating_duration_since(t) < every) {
            continue;
        }
        let lights = status.connected_lights();
        if lights.is_empty() {
            continue;
        }
        read_at = Some(clock::now());
        for mac in lights {
            let Ok(bytes) = parse_mac(&mac) else { continue };
            match hci::link_signal(index, bytes).await {
                Ok(Some(dbm)) => status.signal(&mac, dbm, clock::now()),
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    info!("not allowed to read signal strengths; the web page shows the one from each connect");
                    readable = false;
                    break;
                }
                Err(e) => {
                    debug!(mac = %mac, error = %e, "could not read a signal strength");
                    // One slow answer is one too many to wait for five times.
                    break;
                }
            }
        }
    }
}

/// Let go of the links to lights that are no longer in the config: nobody else
/// will, and a light that stays connected cannot be found, or used by the
/// phone app. Also of one that is not connected: the last run may have been in
/// the middle of connecting to it, and that goes on without anybody waiting for
/// it, until somebody disconnects.
async fn release(adapter: Adapter, recovery: Arc<Recovery>, macs: Vec<String>) {
    // Not in the middle of a reset.
    recovery.step_over().await;
    for mac in macs {
        let light = match ble::find_scanned(&adapter, &mac).await {
            Ok(Some((light, _, _))) => light,
            Ok(None) => continue,
            Err(e) => {
                debug!(mac = %mac, error = %one_line(&e), "could not look for a light to let go of");
                continue;
            }
        };
        let up = ble::is_connected(&light).await;
        match ble::disconnect_outcome(&light).await {
            ble::DisconnectOutcome::Hung => {
                warn!(mac = %mac, "a light that is no longer in the config may still be connected: no answer to the disconnect")
            }
            ble::DisconnectOutcome::Done if up => info!(mac = %mac, "let go of a light that is no longer in the config"),
            ble::DisconnectOutcome::Done => {}
            // "Not connected", nearly always.
            ble::DisconnectOutcome::Failed(e) => {
                debug!(mac = %mac, error = %one_line(&e), "nothing to let go of at a light that is no longer in the config")
            }
        }
    }
}

/// Keep the service status line current: sent only when it changes.
async fn report_status(scan: Arc<ScanCoordinator>, total: usize, health: Arc<controller::Health>) {
    let mut tick = interval(STATUS_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last = String::new();
    loop {
        tick.tick().await;
        let line = status_line(
            scan.connected(),
            total,
            health.stalled.load(Ordering::Relaxed),
            health.discovery_stuck.load(Ordering::Relaxed),
        );
        if line != last {
            sdnotify::status(&line);
            last = line;
        }
    }
}

/// The service's one-line status. Pure. A controller that reaches nobody
/// overrides the count, which would still say the lights are connected.
fn status_line(connected: usize, total: usize, controller_stalled: bool, discovery_stuck: bool) -> String {
    let count = match total {
        0 => return "running — no lights configured; add some on the web page or in the config".into(),
        _ if controller_stalled => return "Bluetooth controller stalled — no light is being reached".into(),
        1 => format!("running — {connected} of 1 light connected"),
        _ => format!("running — {connected} of {total} lights connected"),
    };
    if discovery_stuck {
        format!("{count}; Bluetooth discovery stuck, missing lights cannot reconnect")
    } else {
        count
    }
}

/// Start everything.
async fn start(
    cfg: &Config,
    stack: &mut ble::BleStack,
    attempt: u32,
    kept: &mut Kept,
    page: &Page,
) -> Result<Running> {
    let status = &page.status;
    if attempt > 1 {
        info!(attempt, "restarting the bridge");
    }
    // The ArtNet inputs first, before anything is started: a port already in
    // use must be an error exit, not a warning.
    let (bound, merger) = merge::bind_inputs(&cfg.artnet).await?;
    let merger = kept.merger(&cfg.artnet, merger);

    ble::reset_stack_health();
    let adapter = stack.adapter(&cfg.ble.adapter).await?;
    let manager = stack.manager().context("the BLE session closed while starting")?;
    let adapter_id = ble::adapter_id(&adapter).await;
    let mode = RecoveryMode::parse(&cfg.ble.stale_link_recovery).expect("validated stale_link_recovery");

    let macs: Vec<[u8; 6]> = cfg.lights.iter().map(|l| parse_mac(&l.mac).expect("validated mac")).collect();
    let scan = ScanCoordinator::new();
    let links = Arc::new(KernelLinks::new(macs.clone()));
    let recovery =
        Arc::new(Recovery::new(mode, adapter_id.clone(), kept.resets.clone(), scan.clone(), links.clone()));
    let heard = Arc::new(hci::Heard::new(macs.iter().copied()));
    status.set_heard(Some(heard.clone()));
    status.set_adapter(&adapter_id, &ble::adapter_name(&adapter_id));
    if !kept.released.is_empty() {
        tokio::spawn(release(adapter.clone(), recovery.clone(), kept.released.clone()));
    }

    let mut background: JoinSet<BackgroundExit> = JoinSet::new();
    {
        let window = Duration::from_secs(cfg.ble.scan_window_secs);
        let pause = Duration::from_secs(cfg.ble.scan_pause_secs);
        let work = scan::run(adapter.clone(), scan.clone(), window, pause, recovery.clone());
        forever(&mut background, "BLE discovery scan", work);
    }
    let health = Arc::new(controller::Health::default());
    if cfg.lights.is_empty() {
        // Nothing to look for and nothing to watch: without a light the bridge
        // must not touch an adapter other things may be using.
        warn!("no [[lights]] configured — the bridge will receive ArtNet but drive nothing");
    } else if cfg!(target_os = "linux") {
        watch_controller(&mut background, &adapter_id, &macs, &scan, &recovery, &links, &heard, &health, status);
    }
    let keep = housekeeping(status.clone(), health.clone(), hci::hci_index(&adapter_id));
    forever(&mut background, "web page housekeeping", keep);
    // The one task here that is meant to end: that is how it asks for a restart.
    let watch = AdapterWatch { manager, adapter: adapter.clone(), id: adapter_id };
    background.spawn(async move {
        let reason = stack_watchdog(watch).await;
        BackgroundExit { task: "BLE stack watchdog", reason: Some(reason) }
    });
    if sdnotify::enabled() {
        forever(&mut background, "service status", report_status(scan.clone(), cfg.lights.len(), health));
    }

    let shared = light::Shared {
        adapter: adapter.clone(),
        scan: scan.clone(),
        recovery: recovery.clone(),
        heard,
        links,
        outages: kept.outages.clone(),
        flush_hz: cfg.ble.flush_hz,
        probe_secs: cfg.ble.probe_secs,
        refresh_secs: cfg.ble.refresh_secs,
        status: status.clone(),
    };
    let hold_until = clock::now() + PACKET_GRACE;
    let labels = light_labels(&cfg.lights);
    let mut actors: JoinSet<String> = JoinSet::new();
    let mut universes: HashMap<u16, Vec<Arc<Sink>>> = HashMap::new();
    let mut lights = Vec::with_capacity(cfg.lights.len());
    let mut mailboxes = HashMap::with_capacity(cfg.lights.len());
    for ((light, label), mac) in cfg.lights.iter().zip(labels).zip(macs) {
        let profile = Profile::parse(&light.profile).expect("validated profile");
        announce(light, &label, profile);
        let desired = Desired::starting_at(kept.wanted.get(&mac).copied().unwrap_or_else(|| Wanted::baseline(light)));
        lights.push((mac, desired.clone()));
        let key = normalize_mac(&light.mac);
        status.set_desired(&key, desired.clone());
        let mailbox = Arc::new(Mailbox::default());
        mailboxes.insert(key.clone(), mailbox.clone());
        universes.entry(light.universe).or_default().push(Arc::new(Sink {
            label: label.clone(),
            address: light.address,
            profile,
            cct: CctRange { min: light.cct_min, max: light.cct_max },
            desired: desired.clone(),
            mac: key,
            status: status.clone(),
            starved: AtomicBool::new(false),
        }));
        let actor = LightActor::new(light.clone(), label.clone(), desired, hold_until, shared.clone(), mailbox);
        actors.spawn(async move {
            actor.run().await;
            label
        });
    }

    let base = Instant::now();
    let clocks: HashMap<u16, Arc<AtomicU64>> = universes.keys().map(|&u| (u, Arc::default())).collect();
    let timed = universes
        .iter()
        .map(|(&universe, sinks)| UniverseClock {
            universe,
            last_seen: clocks[&universe].clone(),
            sinks: sinks.clone(),
        })
        .collect();
    spawn_failsafe(&mut background, cfg, base, timed);

    // Only the universes a light is patched to are merged. ArtNet for others is
    // often broadcast on the same network.
    let interest = merge::Interest::only(universes.keys());
    let view = status.clone();
    let listener = tokio::spawn(async move {
        merge::serve_all(
            bound,
            merger,
            interest,
            move |_, _, src, pkt| {
                if clocks.contains_key(&pkt.port_address) {
                    view.artnet(src.ip(), clock::now());
                }
                note_artnet(&clocks, pkt.port_address, base.elapsed().as_millis() as u64);
            },
            move |port_address, data, cause| {
                for sink in universes.get(&port_address).into_iter().flatten() {
                    sink.dispatch(data, cause);
                }
            },
        )
        .await
    });

    let inputs = cfg.artnet.resolved_inputs();
    info!(
        lights = cfg.lights.len(),
        inputs = %inputs.iter().map(|i| format!("{}={}:{}", i.label, i.bind_ip, i.port)).collect::<Vec<_>>().join(", "),
        merge = %if inputs.len() > 1 { cfg.artnet.merge.as_str() } else { "n/a (single input)" },
        failsafe = %cfg.failsafe.mode,
        stale_link_recovery = %mode,
        "bridge running — press Ctrl-C to stop"
    );
    page.control.set_handle(Some(Handle { adapter: adapter.clone(), recovery, scan, lights: mailboxes }));
    page.phase(Phase::Running);
    Ok(Running {
        actors,
        background,
        listener,
        listener_done: false,
        failsafe_mode: cfg.failsafe.mode.clone(),
        lights,
        adapter: Some(adapter),
    })
}

/// Start the tasks that read what the kernel knows and judge the controller by
/// it (Linux; see `hci.rs`, `links.rs`, `controller.rs`).
#[allow(clippy::too_many_arguments)] // one call site, all of it shared state
fn watch_controller(
    background: &mut JoinSet<BackgroundExit>,
    adapter_id: &str,
    macs: &[[u8; 6]],
    scan: &Arc<ScanCoordinator>,
    recovery: &Arc<Recovery>,
    links: &Arc<KernelLinks>,
    heard: &Arc<hci::Heard>,
    health: &Arc<controller::Health>,
    status: &Arc<Status>,
) {
    let Some(index) = hci::hci_index(adapter_id) else {
        warn!(
            adapter = %adapter_id,
            "cannot tell which kernel device this adapter is — a Bluetooth controller that fails will not be noticed"
        );
        return;
    };
    let adverts = Arc::new(hci::Adverts::default());
    let (id, store) = (adapter_id.to_string(), links.clone());
    forever(background, "kernel connection list", async move { links::keep_reading(&id, index, &store).await });
    let (id, count, note) = (adapter_id.to_string(), adverts.clone(), heard.clone());
    forever(background, "advertising report count", async move { hci::count_adverts(&id, index, &count, &note).await });
    let source = Arc::new(controller::Machine {
        index,
        scan: scan.clone(),
        adverts,
        heard: heard.clone(),
        links: links.clone(),
        lights: macs.to_vec(),
    });
    // With "off" the adapter is left alone altogether.
    if recovery.mode() != RecoveryMode::Off {
        let (id, links, status) = (adapter_id.to_string(), links.clone(), status.clone());
        forever(background, "leftover link check", async move { leftover::watch(&id, index, &links, &status).await });
    }
    let (id, recovery, health) = (adapter_id.to_string(), recovery.clone(), health.clone());
    forever(background, "Bluetooth controller check", async move {
        controller::watch(&id, source, recovery, health).await
    });
}

/// Log what drives a light. With the wrong profile it shows white and ignores
/// colour, and this line is what gives that away.
fn announce(light: &LightCfg, label: &str, profile: Profile) {
    info!(
        name = light.name.as_deref().filter(|n| !n.is_empty()).unwrap_or("(unnamed)"),
        label = %label,
        mac = %light.mac,
        profile = %light.profile,
        universe = light.universe,
        channels = %format!("{}-{}", light.address, light.address + profile.channel_count() - 1),
        "configuring light"
    );
}

/// One configured universe: when ArtNet for it last arrived (ms since the start)
/// and the lights it drives.
struct UniverseClock {
    universe: u16,
    last_seen: Arc<AtomicU64>,
    sinks: Vec<Arc<Sink>>,
}

/// ArtNet for `port_address` arrived. What no light is patched to is ignored:
/// on a shared network it would keep the failsafe from ever firing.
fn note_artnet(clocks: &HashMap<u16, Arc<AtomicU64>>, port_address: u16, elapsed_ms: u64) {
    if let Some(clock) = clocks.get(&port_address) {
        clock.store(elapsed_ms, Ordering::Relaxed);
    }
}

/// Start the ArtNet-loss failsafe, if there is anything for it to do. Each
/// universe is timed on its own, from the start of the bridge: one that never
/// receives anything is as lost as one that stops.
fn spawn_failsafe(tasks: &mut JoinSet<BackgroundExit>, cfg: &Config, base: Instant, universes: Vec<UniverseClock>) {
    let mode = FailsafeMode::parse(&cfg.failsafe.mode).unwrap_or(FailsafeMode::Hold);
    let timeout_ms = cfg.failsafe.timeout_secs.saturating_mul(1000);
    if mode == FailsafeMode::Hold || universes.is_empty() {
        return;
    }
    if timeout_ms == 0 {
        warn!(%mode, "failsafe.timeout_secs = 0 → behaves like 'hold'");
        return;
    }
    forever(tasks, "ArtNet-loss failsafe", failsafe_loop(mode, timeout_ms, base, universes));
}

/// What the failsafe does for one universe on one tick. A value of its own, so
/// that every warning provably gets its release line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailsafeEdge {
    /// Nothing has changed.
    Idle,
    /// ArtNet has just been lost.
    Lost,
    /// ArtNet is back.
    Back,
}

/// Decide one universe's tick at `now`: its last packet came at `seen`, and the
/// failsafe is in force for the silence that began at `applied`. Any packet lifts
/// it from the lights, also one that came and went between two ticks, so a new
/// silence always means applying it again. Pure.
fn failsafe_edge(now: u64, seen: u64, timeout_ms: u64, applied: Option<u64>) -> FailsafeEdge {
    let lost = now.saturating_sub(seen) >= timeout_ms;
    match applied {
        _ if lost && applied != Some(seen) => FailsafeEdge::Lost,
        Some(_) if !lost => FailsafeEdge::Back,
        _ => FailsafeEdge::Idle,
    }
}

/// The failsafe. Takes over each light of a universe that goes quiet; the next
/// packet that reaches the light ends it ([`Desired`]). Never returns.
async fn failsafe_loop(mode: FailsafeMode, timeout_ms: u64, base: Instant, universes: Vec<UniverseClock>) {
    let mut tick = interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut applied = vec![None; universes.len()];
    loop {
        tick.tick().await;
        for (u, applied) in universes.iter().zip(&mut applied) {
            let seen = u.last_seen.load(Ordering::Relaxed);
            let now = base.elapsed().as_millis() as u64;
            match failsafe_edge(now, seen, timeout_ms, *applied) {
                FailsafeEdge::Idle => {}
                FailsafeEdge::Back => {
                    *applied = None;
                    info!(%mode, universe = u.universe, lights = u.sinks.len(), "ArtNet resumed for this universe — failsafe released");
                }
                FailsafeEdge::Lost => {
                    u.sinks.iter().for_each(|s| s.desired.fail_safe(mode));
                    // A packet that arrived in between has been overridden.
                    if u.last_seen.load(Ordering::Relaxed) != seen {
                        u.sinks.iter().for_each(|s| s.desired.resume());
                        continue;
                    }
                    *applied = Some(seen);
                    warn!(
                        %mode, universe = u.universe, lights = u.sinks.len(),
                        idle_secs = now.saturating_sub(seen) / 1000,
                        "ArtNet lost for this universe — applying failsafe"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{LightState, Mode};

    const PACKET: Cause = Cause::Packet { changed: true };

    fn sink(address: u16, profile: Profile) -> Arc<Sink> {
        Arc::new(Sink {
            label: "test".into(),
            address,
            profile,
            cct: CctRange::default(),
            desired: Desired::starting_at(Wanted::baseline(&cfg_light("AA:BB:CC:DD:EE:01", None))),
            mac: String::new(),
            status: Arc::default(),
            starved: AtomicBool::new(false),
        })
    }

    fn cfg_light(mac: &str, name: Option<&str>) -> LightCfg {
        LightCfg {
            mac: mac.into(),
            name: name.map(str::to_string),
            driver: "auto".into(),
            profile: "rgb".into(),
            universe: 0,
            address: 1,
            power_on_connect: true,
            cct_min: 32,
            cct_max: 56,
            cmd_type: 2,
        }
    }

    #[test]
    fn a_new_config_lets_go_of_the_lights_that_are_not_in_it() {
        let (a, b) = ("AA:BB:CC:DD:EE:01", "AA:BB:CC:DD:EE:02");
        let with = |macs: &[&str]| Config { lights: macs.iter().map(|m| cfg_light(m, None)).collect(), ..Config::default() };
        let mut cfg = with(&[a, b]);
        let mut kept = Kept::default();
        for l in &cfg.lights {
            kept.wanted.insert(parse_mac(&l.mac).unwrap(), Wanted::baseline(l));
        }
        let page = Page::new(&cfg, None, kept.resets.clone());
        let mut order = |macs: &[&str]| {
            follow(Order { cfg: with(macs), why: "test".into() }, &mut cfg, &mut kept, &page);
            (kept.released.clone(), kept.wanted.len(), page.status.label(b).is_some())
        };
        assert_eq!(order(&[&a.to_lowercase()]), (vec![b.to_string()], 1, false));
        // Back before a run could let it go: it stays, and starts afresh.
        assert_eq!(order(&[a, b]), (vec![], 1, true));
        assert_eq!(order(&[a, b]), (vec![], 1, true));
    }

    #[test]
    fn light_labels_disambiguate_only_when_they_collide() {
        // The common case must be untouched: distinct names stay verbatim.
        let labels = light_labels(&[
            cfg_light("AA:BB:CC:DD:EE:01", Some("Key light")),
            cfg_light("AA:BB:CC:DD:EE:02", Some("Fill")),
        ]);
        assert_eq!(labels, vec!["Key light", "Fill"]);

        // `add` fills the name from the model catalog, so adding two TL120Cs
        // names BOTH of them "TL120C" — and every per-light log line carries
        // only the label, which made them indistinguishable at runtime.
        let labels = light_labels(&[
            cfg_light("D6:50:F2:F6:BB:1B", Some("TL120C")),
            cfg_light("CB:33:5A:EE:5A:7C", Some("TL120C")),
            cfg_light("FA:F8:A9:B9:41:1C", Some("TL21C")),
        ]);
        assert_eq!(labels, vec!["TL120C (BB:1B)", "TL120C (5A:7C)", "TL21C"]);

        // Unnamed / empty-named lights fall back to their normalised MAC, which
        // config validation already guarantees is unique.
        let labels = light_labels(&[
            cfg_light("aa-bb-cc-dd-ee-01", None),
            cfg_light("AA:BB:CC:DD:EE:02", Some("")),
        ]);
        assert_eq!(labels, vec!["AA:BB:CC:DD:EE:01", "AA:BB:CC:DD:EE:02"]);

        // Same name AND same last two octets: the short suffix is not enough, so
        // the full MAC is spelled out. Without this fallback both would still
        // read "Tube (EE:FF)" and the fix would not actually fix anything.
        let labels = light_labels(&[
            cfg_light("AA:BB:CC:DD:EE:FF", Some("Tube")),
            cfg_light("11:22:33:44:EE:FF", Some("Tube")),
        ]);
        assert_eq!(
            labels,
            vec!["Tube (AA:BB:CC:DD:EE:FF)", "Tube (11:22:33:44:EE:FF)"]
        );

        // Whatever the shape, the result must be unique — that is the property
        // the whole function exists for.
        for lights in [
            vec![cfg_light("AA:BB:CC:DD:EE:01", Some("x")), cfg_light("AA:BB:CC:DD:EE:02", Some("x"))],
            vec![
                cfg_light("AA:BB:CC:DD:EE:FF", Some("t")),
                cfg_light("11:22:33:44:EE:FF", Some("t")),
                cfg_light("99:88:77:66:EE:FF", Some("t")),
                cfg_light("00:00:00:00:00:01", None),
            ],
            vec![],
        ] {
            let labels = light_labels(&lights);
            let unique: std::collections::HashSet<&String> = labels.iter().collect();
            assert_eq!(unique.len(), labels.len(), "labels not unique: {labels:?}");
        }
    }

    #[test]
    fn dispatch_maps_the_light_slice() {
        // `rgb` at address 4 reads channels 4-6 = pure green.
        let s = sink(4, Profile::Rgb);
        s.dispatch(&[0, 0, 0, 0, 255, 0], PACKET);
        let st = s.desired.current();
        assert_eq!(st.mode, Mode::Hsi);
        assert_eq!((st.hue, st.sat, st.brightness), (120, 100, 100));
        assert!(!s.starved.load(Ordering::Relaxed));
    }

    #[test]
    fn dispatch_holds_and_flags_when_channels_are_past_the_data() {
        // A light at ch26-28 fed a universe that only carries 12 channels gets
        // no update at all — the condition must latch (so it's logged once).
        let s = sink(26, Profile::Rgb);
        let before = s.desired.current();
        for received in [12, 20] {
            s.dispatch(&vec![255; received], PACKET);
            assert!(s.starved.load(Ordering::Relaxed), "short data should latch the flag");
            assert_eq!(s.desired.current(), before, "state must be untouched");
            assert!(!s.desired.is_live(), "nothing has asked this light for anything");
        }
        // Data grows to cover the light: flag clears and the state flows again.
        let mut full = vec![0u8; 28];
        full[25] = 255; // ch26 = red
        s.dispatch(&full, PACKET);
        assert!(!s.starved.load(Ordering::Relaxed), "recovery should clear the flag");
        assert_eq!(s.desired.current().brightness, 100);
    }

    #[test]
    fn a_source_that_times_out_does_not_end_the_failsafe() {
        let s = sink(1, Profile::Rgb);
        s.dispatch(&[255, 255, 255], PACKET);
        s.desired.fail_safe(FailsafeMode::Blackout);
        s.dispatch(&[100, 100, 100], Cause::SourceLost);
        assert_eq!(s.desired.current().brightness, 0, "both sources are dead; the lights stay dark");
        // A packet does, even one that changes nothing.
        s.dispatch(&[100, 100, 100], Cause::Packet { changed: false });
        assert_ne!(s.desired.current().brightness, 0);
    }

    #[test]
    fn artnet_for_an_unconfigured_universe_does_not_feed_the_failsafe() {
        // ArtNet is routinely broadcast. Before this, ANY ArtDmx reaching the
        // port reset the (then global) idle clock, so a console streaming
        // universes we drive nothing on kept the failsafe from ever firing.
        let clocks: HashMap<u16, Arc<AtomicU64>> =
            [(0u16, Arc::new(AtomicU64::new(0)))].into_iter().collect();

        note_artnet(&clocks, 0, 5_000);
        assert_eq!(clocks[&0].load(Ordering::Relaxed), 5_000);

        note_artnet(&clocks, 9999, 9_000);
        assert_eq!(clocks[&0].load(Ordering::Relaxed), 5_000, "foreign universe must not count");
        assert_eq!(clocks.len(), 1, "an unconfigured universe must not be tracked");
    }

    #[test]
    fn each_universe_keeps_its_own_idle_clock() {
        // Lights on two universes: traffic on one must not vouch for the other.
        let clocks: HashMap<u16, Arc<AtomicU64>> =
            [(0u16, Arc::new(AtomicU64::new(0))), (1u16, Arc::new(AtomicU64::new(0)))]
                .into_iter()
                .collect();

        note_artnet(&clocks, 0, 7_000);
        assert_eq!(clocks[&0].load(Ordering::Relaxed), 7_000);
        assert_eq!(clocks[&1].load(Ordering::Relaxed), 0, "universe 1 has heard nothing");
    }

    /// A universe's clock, and its one light.
    type Universe = (Arc<AtomicU64>, Arc<Sink>);

    /// A failsafe over the given number of universes, each with one lit light.
    fn failsafe(mode: FailsafeMode, timeout_ms: u64, base: Instant, universes: u16) -> (JoinHandle<()>, Vec<Universe>) {
        let parts: Vec<Universe> = (0..universes)
            .map(|_| {
                let s = sink(1, Profile::Rgb);
                s.dispatch(&[200, 200, 200], PACKET);
                (Arc::new(AtomicU64::new(0)), s)
            })
            .collect();
        let clocks = parts
            .iter()
            .enumerate()
            .map(|(i, (seen, s))| UniverseClock { universe: i as u16, last_seen: seen.clone(), sinks: vec![s.clone()] })
            .collect();
        (tokio::spawn(failsafe_loop(mode, timeout_ms, base, clocks)), parts)
    }

    #[tokio::test]
    async fn failsafe_fires_per_universe_not_globally() {
        // Two universes, one still receiving and one gone quiet: only the dead
        // one's light goes dark. (Real time: the clocks are std Instants.)
        let base = Instant::now();
        let (task, parts) = failsafe(FailsafeMode::Blackout, 1000, base, 2);
        for _ in 0..18 {
            parts[0].0.store(base.elapsed().as_millis() as u64, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        task.abort();
        assert_eq!(parts[0].1.desired.current().brightness, 78, "a universe still receiving must be untouched");
        assert_eq!(parts[1].1.desired.current().brightness, 0, "the silent universe's light must black out");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn lights_stay_dark_through_a_merge_timeout_during_the_failsafe() {
        // Two inputs die one after the other. The failsafe (1 s) blacks the
        // light out; the merger then drops the first input (3 s) and what the
        // second last sent takes over. It is a race between two timers, so many
        // rigs at once.
        async fn rig() -> Option<u8> {
            let s1 = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let s2 = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let (a1, a2) = (s1.local_addr().unwrap(), s2.local_addr().unwrap());
            let base = Instant::now();
            let (task, mut parts) = failsafe(FailsafeMode::Blackout, 1000, base, 1);
            let (seen, s) = parts.remove(0);
            let light = s.clone();
            let pump = tokio::spawn(merge::serve_all(
                vec![merge::Input { sock: s1, label: "a".into() }, merge::Input { sock: s2, label: "b".into() }],
                SharedMerger::new(merge::Merger::new(merge::MergeMode::Htp, Duration::from_secs(3), 2)),
                merge::Interest::All,
                move |_, _, _, _| seen.store(base.elapsed().as_millis() as u64, Ordering::Relaxed),
                move |_, data, cause| s.dispatch(data, cause),
            ));
            let tx = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            tx.send_to(&crate::artnet::encode_artdmx(0, 0, &[255; 3]), a1).await.unwrap();
            tokio::time::sleep(Duration::from_millis(1200)).await;
            tx.send_to(&crate::artnet::encode_artdmx(0, 0, &[100; 3]), a2).await.unwrap();
            tokio::time::sleep(Duration::from_millis(1700)).await;
            let mut lit = None;
            while base.elapsed() < Duration::from_millis(5200) {
                lit = lit.or(Some(light.desired.current().brightness).filter(|b| *b != 0));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            task.abort();
            pump.abort();
            lit
        }
        let rigs: Vec<_> = (0..40).map(|_| tokio::spawn(rig())).collect();
        for r in rigs {
            assert_eq!(r.await.unwrap(), None, "the light came back on during the failsafe");
        }
    }

    #[test]
    fn the_failsafe_is_applied_and_released_once_per_silence() {
        use FailsafeEdge::*;
        let mut applied = None;
        for (now, seen, expected) in [
            (999, 0, Idle),
            (1000, 0, Lost),
            (5000, 0, Idle),
            (6000, 5900, Back),
            (6500, 6400, Idle),
            (7400, 6400, Lost),
            // One packet, and nobody looked until long after it.
            (9000, 7500, Lost),
            (9500, 7500, Idle),
        ] {
            let edge = failsafe_edge(now, seen, 1000, applied);
            assert_eq!(edge, expected, "at {now}, the last packet at {seen}");
            match edge {
                Idle => {}
                Lost => applied = Some(seen),
                Back => applied = None,
            }
        }
    }

    #[test]
    fn a_restart_leaves_a_light_to_the_console_that_had_it() {
        // Two consoles, `ltp`. The first lit the light, the second then switched
        // it off, and both go on repeating what they last sent.
        let mut section = Config::default().artnet;
        let mut kept = Kept::default();
        let mut merger = |section: &config::ArtNet| {
            let new = merge::Merger::new(merge::MergeMode::Ltp, Duration::from_secs(10), 2);
            kept.merger(section, SharedMerger::new(new))
        };
        let send = |m: &SharedMerger, input, value| m.lock().ingest(input, 0, &[value], Instant::now()).1[0];
        let before = merger(&section);
        assert_eq!(send(&before, 0, 255), 255);
        assert_eq!(send(&before, 1, 0), 0);
        let after = merger(&section);
        assert_eq!(send(&after, 0, 255), 0, "nobody has touched anything, and the light is on");
        section.port += 1;
        assert_eq!(send(&merger(&section), 0, 255), 255, "other inputs, nothing to go on with");
    }

    #[tokio::test]
    async fn spawn_failsafe_registers_a_supervised_task_only_when_armed() {
        // The failsafe must be SUPERVISED, not detached: a panic in a detached
        // task silently disarms the failsafe for the rest of the process while
        // the bridge keeps reporting healthy. Pinning that it lands in the
        // caller's JoinSet is what keeps it inside `run`'s fatal select!.
        // The three "nothing to do" cases must still spawn nothing at all.
        let base = Instant::now();
        let count = |mode: &str, timeout_secs: u64, universes: usize| {
            let mut cfg = Config::default();
            cfg.failsafe.mode = mode.into();
            cfg.failsafe.timeout_secs = timeout_secs;
            let clocks: Vec<UniverseClock> = (0..universes)
                .map(|i| UniverseClock {
                    universe: i as u16,
                    last_seen: Arc::new(AtomicU64::new(0)),
                    sinks: vec![sink(1, Profile::Rgb)],
                })
                .collect();
            let mut tasks: JoinSet<BackgroundExit> = JoinSet::new();
            spawn_failsafe(&mut tasks, &cfg, base, clocks);
            tasks.len()
        };
        assert_eq!(count("blackout", 5, 1), 1, "an armed failsafe must be supervised");
        assert_eq!(count("poweroff", 5, 2), 1, "one task covers every universe");
        assert_eq!(count("hold", 5, 1), 0, "hold has nothing to run");
        assert_eq!(count("blackout", 0, 1), 0, "timeout_secs = 0 behaves like hold");
        assert_eq!(count("blackout", 5, 0), 0, "no lights ⇒ nothing to fail safe");
    }

    #[tokio::test]
    async fn a_run_hands_what_each_light_should_show_to_the_next() {
        let s = sink(1, Profile::Rgb);
        s.dispatch(&[0, 0, 0], PACKET);
        let mac = parse_mac("AA:BB:CC:DD:EE:01").unwrap();
        let running = Running {
            actors: JoinSet::new(),
            background: JoinSet::new(),
            listener: tokio::spawn(async { Ok(()) }),
            listener_done: false,
            failsafe_mode: "hold".into(),
            lights: vec![(mac, s.desired.clone())],
            adapter: None,
        };
        let next = Desired::starting_at(running.wanted()[&mac]);
        assert_eq!(next.current(), s.desired.current(), "a dark light comes back dark");
        assert_eq!(next.current(), LightState { ..map_dmx(Profile::Rgb, &[0, 0, 0], CctRange::default()) });
        running.shutdown().await;
    }

    #[test]
    fn restart_policy_backs_off_and_resets_after_a_healthy_run() {
        let mut p = RestartPolicy::default();
        let crash = Duration::from_secs(1);
        assert_eq!(p.next_delay(crash), Duration::from_secs(5));
        assert_eq!(p.next_delay(crash), Duration::from_secs(10));
        assert_eq!(p.next_delay(crash), Duration::from_secs(20));
        for _ in 0..10 {
            p.next_delay(crash);
        }
        assert_eq!(p.next_delay(crash), RestartPolicy::MAX_DELAY, "capped");
        // A run that lasted long enough is not a crash loop: back to the start.
        assert_eq!(p.next_delay(RestartPolicy::HEALTHY_RUN), Duration::from_secs(5));
        assert_eq!(p.next_delay(Duration::from_secs(3600)), Duration::from_secs(5));
        // Never overflows, however many consecutive failures pile up.
        for _ in 0..100 {
            assert!(p.next_delay(crash) <= RestartPolicy::MAX_DELAY);
        }
    }

    #[tokio::test]
    async fn run_rejects_an_invalid_config_instead_of_panicking() {
        // `run` is a public entry point, and the lights' tasks count on a config
        // that was validated.
        let mut cfg = Config::default();
        cfg.lights.push(crate::config::LightCfg {
            mac: "not-a-mac".into(),
            name: None,
            driver: "auto".into(),
            profile: "rgb".into(),
            universe: 0,
            address: 1,
            power_on_connect: true,
            cct_min: 32,
            cct_max: 56,
            cmd_type: 2,
        });
        let err = run(cfg, RunOptions::default()).await.expect_err("invalid config must be an error");
        assert!(format!("{err:#}").contains("invalid bridge configuration"));
    }

    #[test]
    fn service_status_line_counts_connected_lights() {
        assert_eq!(status_line(0, 5, false, false), "running — 0 of 5 lights connected");
        assert_eq!(status_line(4, 5, false, false), "running — 4 of 5 lights connected");
        assert_eq!(status_line(1, 1, false, false), "running — 1 of 1 light connected");
        // A fresh package install runs on the example config, which has no
        // lights: say what to do rather than "0 of 0".
        assert!(status_line(0, 0, false, false).contains("no lights configured"));
        // Whatever the controller is up to.
        assert!(status_line(0, 0, false, true).contains("no lights configured"));
        assert!(status_line(0, 0, true, false).contains("no lights configured"));
    }

    #[test]
    fn service_status_line_does_not_count_lights_on_a_stalled_controller() {
        for stuck in [false, true] {
            let line = status_line(4, 5, true, stuck);
            assert!(line.contains("stalled"), "{line}");
            assert!(!line.contains("connected"), "{line}");
        }
    }

    #[test]
    fn service_status_line_says_why_missing_lights_are_not_coming_back() {
        assert_eq!(
            status_line(2, 5, false, true),
            "running — 2 of 5 lights connected; Bluetooth discovery stuck, missing lights cannot reconnect"
        );
    }
}
