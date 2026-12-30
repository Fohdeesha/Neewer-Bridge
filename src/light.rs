//! One task per configured light, for as long as the bridge runs. It finds the
//! light, connects, keeps it showing what it should ([`Desired`]), and starts
//! over when the link goes, for ever. The light is bound by its MAC, so the
//! DMX mapping never depends on the order lights are switched on or found.
//!
//! In a session it:
//!
//! - **flushes** the latest state at `flush_hz`, only when it changed: ArtNet
//!   comes faster than BLE goes, and only the newest state matters;
//! - **repeats** an unchanged state now and then: these lights acknowledge
//!   nothing, and a lost frame would otherwise stay lost;
//! - **probes** the link every `probe_secs`: a GATT read where the platform has
//!   something to read (Windows), and otherwise whether the status queries are
//!   accepted (BlueZ);
//! - **compares** the platform's word with the kernel's (`links.rs`).
//!
//! It is also what sends a light new firmware ([`Session::update`]), since it holds
//! the link; the light gets nothing else meanwhile.
//!
//! What it does not do is judge a light by its replies. Some never answer, and
//! recycling a link that works for being quiet was tried and did more harm than
//! good. A light that ignores everything with the adapter right next to it needs
//! its own power switched off and on.
//!
//! Two things can go wrong that a reconnect does not fix, and both go to
//! the shared recovery (`recovery.rs`): a platform record that says connected
//! with no link behind it ([`LightActor::parked`]), and a light that is there but
//! cannot be reached (`outage.rs`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use btleplug::api::Characteristic;
use btleplug::platform::{Adapter, Peripheral};
use futures::StreamExt;
use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, error, info, trace, warn};

use crate::ble::{self, ConnectError, DisconnectOutcome, LinkState, NeewerChars, NotifyStream};
use crate::clock;
use crate::config::{parse_mac, LightCfg};
use crate::control::{LightCmd, Mailbox, NewFirmware};
use crate::desired::Desired;
use crate::driver::Driver;
use crate::firmware::{self, Link, Progress, FRAGMENT_GAP};
use crate::hci::Heard;
use crate::links::{self, HalfClosed, KernelLinks, LinkEdge, LinkWatch};
use crate::logging::{one_line, Repeats};
use crate::outage::{self, Outage, Outages};
use crate::pace::{self, Pacer};
use crate::profile::Profile;
use crate::protocol::replies::{self, Reply};
use crate::protocol::{queries, LightState, Mode};
use crate::recovery::{Check, Outcome, Problem, Recovery, Request, StepOutcome, ASK_WITHIN};
use crate::scan::{Hurry, ScanCoordinator, SearchGuard};
use crate::status::Status;

/// How often a light the platform does not list is looked for among what the
/// scan has found.
const FIND_POLL: Duration = Duration::from_secs(2);
/// How long it has been missing before that is worth a warning.
const MISSING_AFTER: Duration = Duration::from_secs(60);
/// How long before the scan for it slows down (see `scan.rs`).
const LONG_MISSING: Duration = Duration::from_secs(3600);
/// Between the end of one attempt and the next, plus up to 3 s that differ from
/// light to light: several reconnecting in step starve each other.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(4);
/// A session shorter than this was no better than a failed attempt.
const WORTH_HAVING: Duration = Duration::from_secs(10);
/// How long a probe's read may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(12);
/// Failed probes in a row before the link counts as dead.
const MAX_PROBE_FAILURES: u32 = 3;
/// How often a session compares the kernel's view of its link with the
/// platform's.
const LINK_CHECK: Duration = Duration::from_secs(5);
/// A link younger than this is not dropped to be made again.
const SETTLED: Duration = Duration::from_secs(5);
/// How often a light parked on a stale record looks whether it has cleared.
const STALE_RECHECK: Duration = Duration::from_secs(60);

/// Between the light saying it has all of its new firmware and letting go of it.
const INSTALLS: Duration = Duration::from_secs(2);

/// Between status queries, so the light's reply queue keeps up.
const QUERY_SPACING: Duration = Duration::from_millis(60);
/// After a power-on, everything is sent once more this much later, in case the
/// first copy was lost all the same.
const REASSERT_AFTER: Duration = Duration::from_secs(1);

/// What every light's task shares.
#[derive(Clone)]
pub struct Shared {
    pub adapter: Adapter,
    pub scan: Arc<ScanCoordinator>,
    pub recovery: Arc<Recovery>,
    /// When each light was last heard advertising.
    pub heard: Arc<Heard>,
    /// The kernel's connection list.
    pub links: Arc<KernelLinks>,
    /// Kept across internal restarts.
    pub outages: Outages,
    pub flush_hz: u32,
    pub probe_secs: u64,
    /// `[ble] refresh_secs`: repeat an unchanged steady state this often (0 =
    /// never).
    pub refresh_secs: u64,
    /// Told how the light is doing, for the web page.
    pub status: Arc<Status>,
}

/// One light's task.
pub struct LightActor {
    cfg: LightCfg,
    mac: [u8; 6],
    /// What its log lines call it. The bridge picks one per light, so two that
    /// share a name can be told apart.
    label: String,
    desired: Arc<Desired>,
    /// Until when a session waits for the console's first packet, rather than
    /// send the state the light started from (see [`holds_back`]).
    hold_until: Instant,
    shared: Shared,
    /// What the web page wants of this light.
    wishes: Arc<Mailbox>,
    /// Attempts in a row that led to no session [`WORTH_HAVING`].
    failed: u32,
    /// For lines that would otherwise repeat with every attempt.
    repeats: Repeats,
    /// The last line about this light says it is not connected, so the next
    /// time it is, that is said too.
    said_gone: bool,
}

/// A light the platform lists.
struct Found {
    peripheral: Peripheral,
    name: String,
    /// Its signal when it was last heard advertising. The platform forgets it
    /// once connected.
    rssi: Option<i16>,
}

/// Why a session ended.
enum End {
    Failed(anyhow::Error),
    /// The platform still says connected, the kernel has no link.
    HalfClosed(HalfClosed),
    /// Somebody wants it connected again ([`LightCmd::Reconnect`]).
    Asked,
    /// It has new firmware, and restarts with it.
    Updated,
}

/// What a session leaves for the light's task to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    /// Let the link go, and connect again after a pause.
    Pause,
    /// The same without the pause.
    AtOnce,
    /// The platform's record is stale: wait for it to clear.
    Park,
}

impl From<anyhow::Error> for End {
    fn from(e: anyhow::Error) -> Self {
        End::Failed(e)
    }
}

impl LightActor {
    pub fn new(
        cfg: LightCfg,
        label: String,
        desired: Arc<Desired>,
        hold_until: Instant,
        shared: Shared,
        wishes: Arc<Mailbox>,
    ) -> Self {
        let mac = parse_mac(&cfg.mac).expect("validated mac");
        Self { cfg, mac, label, desired, hold_until, shared, wishes, failed: 0, repeats: Repeats::default(), said_gone: true }
    }

    /// Sleep, unless a reconnect is asked for (`true`): there is no use in
    /// waiting then. Neither a blink nor an update can be done without a link, and
    /// their question is dropped, which is an answer.
    async fn sleep_or_asked(&self, dur: Duration) -> bool {
        let deadline = tokio::time::sleep(dur);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => return false,
                cmd = self.wishes.next() => match cmd {
                    LightCmd::Reconnect => return true,
                    LightCmd::Blink(_) | LightCmd::Update(_) => {}
                },
            }
        }
    }

    /// Connect and serve, over and over. Never returns.
    pub async fn run(mut self) {
        let profile = Profile::parse(&self.cfg.profile).expect("validated profile");
        let mut attempt: u64 = 0;
        // Held for as long as the light is not connected.
        let mut search: Option<SearchGuard> = None;
        loop {
            attempt += 1;
            self.check_outage().await;
            let guard = search.get_or_insert_with(|| self.shared.scan.search(Hurry::No));
            let found = self.find(guard).await;
            if self.shared.recovery.step_over().await {
                // What was found before a reset may be gone after it.
                tokio::time::sleep(jitter(self.mac, attempt)).await;
                continue;
            }
            self.shared.status.found(&self.cfg.mac, &found.name, clock::now());
            // The name is not always known yet when the light is found by its
            // MAC, and `driver = "auto"` tells a Home light by it.
            let name = if found.name.is_empty() { self.cfg.name.as_deref().unwrap_or("") } else { &found.name };
            let driver = Driver::resolve(&self.cfg.driver, profile, self.mac, name, self.cfg.cmd_type);
            let quiet = self.repeats.due("connecting", clock::now()).is_none();
            if quiet {
                debug!(light = %self.label, attempt, rssi = ?found.rssi, "connecting");
            } else {
                info!(light = %self.label, ble_name = %found.name, driver = driver.label(), rssi = ?found.rssi, "connecting");
            }
            let mut then = Then::Pause;
            self.failed += 1;
            match ble::connect_and_verify(&found.peripheral).await {
                Ok(chars) => {
                    search = None;
                    then = self.serve(&found, &chars, &driver).await;
                }
                Err(e) => self.connect_failed(&e),
            }
            if then == Then::Park {
                // No disconnect: with no link behind the record, BlueZ may
                // never answer one.
                self.parked(&found.peripheral).await;
            } else if self.release(&found.peripheral).await {
                search = None;
                self.parked(&found.peripheral).await;
            }
            if then == Then::AtOnce {
                self.failed = 0;
                continue;
            }
            let backoff = backoff(self.failed, self.shared.scan.connected() > 0) + jitter(self.mac, attempt);
            debug!(light = %self.label, failed = self.failed, backoff_secs = backoff.as_secs_f32(), "reconnecting after a pause");
            if self.sleep_or_asked(backoff).await {
                self.failed = 0;
            }
        }
    }

    /// Run a session to its end.
    async fn serve(&mut self, found: &Found, chars: &NeewerChars, driver: &Driver) -> Then {
        self.connected();
        let live = self.shared.scan.begin_session();
        let began = clock::now();
        let replies = self.subscribe(&found.peripheral, chars).await;
        let Err(end) = Session::begin(self, found, chars, driver, replies).await.run().await;
        drop(live);
        let now = clock::now();
        let lasted = now.saturating_duration_since(began);
        if lasted >= WORTH_HAVING {
            self.failed = 0;
        }
        let lasted_secs = lasted.as_secs();
        let alone = self.shared.scan.connected() == 0;
        let settled = self.outage(|o| o.not_connected(now, alone));
        if settled {
            self.repeats.clear();
        }
        match end {
            End::Asked | End::Updated => self.shared.status.hung_up(&self.cfg.mac, now),
            _ => self.shared.status.dropped(&self.cfg.mac, now),
        }
        match end {
            End::Asked => {
                self.said_gone = true;
                info!(light = %self.label, lasted_secs, "dropping the link to connect again, as asked");
                Then::AtOnce
            }
            End::Updated => {
                self.said_gone = true;
                info!(light = %self.label, "the light has its new firmware and restarts with it");
                Then::Pause
            }
            End::HalfClosed(gone) => {
                self.said_gone = true;
                error!(
                    light = %self.label, lasted_secs, down_secs = gone.down_for.as_secs(),
                    kernel_link = gone.state.map_or("none", links::state_name),
                    "the kernel has lost this light's link while the platform still calls it connected: \
                     every command sent to it is going nowhere"
                );
                Then::Park
            }
            End::Failed(e) => {
                // By its cause: the text around it holds the frame that was
                // being written.
                let error = one_line(&e);
                match self.repeats.due(&format!("session: {}", e.root_cause()), now) {
                    Some(unlogged) => {
                        self.said_gone = true;
                        warn!(light = %self.label, lasted_secs, unlogged, error = %error, "session ended; reconnecting")
                    }
                    None => debug!(light = %self.label, lasted_secs, error = %error, "session ended; reconnecting"),
                }
                Then::Pause
            }
        }
    }

    /// Subscribe to the light's status replies. It works without them too, so a
    /// failure is only worth a line; returns whether that was logged.
    async fn subscribe(&mut self, p: &Peripheral, chars: &NeewerChars) -> (Option<NotifyStream>, bool) {
        let Some(notify) = &chars.notify else { return (None, false) };
        match ble::subscribe_notify(p, notify).await {
            Ok(stream) => (Some(stream), false),
            Err(e) => {
                let warned = self.repeats.due("subscribing", clock::now()).is_some();
                if warned {
                    warn!(light = %self.label, error = %one_line(&e), "no status replies from this light: subscribing failed");
                }
                (None, warned)
            }
        }
    }

    /// The light is connected: note it, and say so if the log says otherwise.
    fn connected(&mut self) {
        let now = clock::now();
        let (lasted, resets) = self.outage(|o| {
            let seen = (o.lasted(now), o.resets());
            o.connected(now);
            seen
        });
        if !std::mem::take(&mut self.said_gone) {
            debug!(light = %self.label, "connected");
        } else if lasted >= outage::RESET_AFTER {
            info!(light = %self.label, lost_secs = lasted.as_secs(), resets, "connected, after a long outage");
        } else {
            info!(light = %self.label, "connected");
        }
    }

    fn connect_failed(&mut self, e: &ConnectError) {
        let now = clock::now();
        if e.reached || e.up_for.is_some() {
            let alone = self.shared.scan.connected() == 0;
            self.outage(|o| o.link_ended(now, e.reached && !alone));
        }
        self.shared.status.no_answer(&self.cfg.mac, now);
        let link_up_secs = e.up_for.map(|t| tracing::field::display(format!("{:.1}", t.as_secs_f32())));
        match self.repeats.due(&e.what, now) {
            Some(unlogged) => {
                self.said_gone = true;
                warn!(light = %self.label, link_up_secs, unlogged, "{}", e.what)
            }
            None => debug!(light = %self.label, link_up_secs, "{}", e.what),
        }
    }

    /// Give the link up, so nothing is left half open. Returns whether the
    /// platform's record of the light turns out to be stale: it says connected,
    /// and leaves two disconnects unanswered.
    async fn release(&self, p: &Peripheral) -> bool {
        match ble::disconnect_outcome(p).await {
            DisconnectOutcome::Done => return false,
            DisconnectOutcome::Failed(e) => {
                debug!(light = %self.label, error = %one_line(&e), "disconnect returned an error (ignored)");
                return false;
            }
            DisconnectOutcome::Hung => {}
        }
        // A daemon that is merely busy also leaves one unanswered, and a reset
        // over that would drop every light for nothing. So it takes the
        // platform's positive word that the light is connected.
        match ble::link_state(p).await {
            LinkState::Unknown(e) => warn!(
                light = %self.label, error = %one_line(&e),
                "a disconnect went unanswered and the platform does not say whether the light is connected"
            ),
            LinkState::Down => debug!(light = %self.label, "a disconnect went unanswered, but the light is disconnected"),
            LinkState::Up if matches!(ble::disconnect_outcome(p).await, DisconnectOutcome::Hung) => return true,
            LinkState::Up => info!(light = %self.label, "a disconnect went unanswered once; the second one worked"),
        }
        false
    }

    /// Whether the platform still calls the light connected with no working
    /// link behind it; `unknown` if it does not say. The kernel is asked too,
    /// with a reading taken from now on: a light that came back by itself after
    /// a power-cycle is connected for real.
    async fn still_stale(&self, p: &Peripheral, unknown: bool) -> bool {
        match ble::link_state(p).await {
            LinkState::Down => false,
            LinkState::Unknown(_) => unknown,
            LinkState::Up => {
                let conns = self.shared.links.fresh_list(clock::now()).await;
                links::record_stale(true, conns.map(|c| links::view(&c, self.mac)))
            }
        }
    }

    /// The platform's record of the light is stale. A connect would do nothing
    /// and a disconnect might never be answered, so stay off the bus: ask for a
    /// reset when one is due, and look now and then whether the record has
    /// cleared. Returns once it has.
    async fn parked(&mut self, p: &Peripheral) {
        let (label, mode) = (self.label.clone(), self.shared.recovery.mode());
        let since = clock::now();
        let mut ask_at = since;
        let mut said = Repeats::default();
        let _shown = Parked::show(&self.shared.status, &self.cfg.mac);
        warn!(
            light = %label, mode = %mode,
            "the platform calls this light connected but there is no link (stale device record); \
             starting recovery"
        );
        loop {
            let now = clock::now();
            if now >= ask_at {
                let request = Request { problem: Problem::StaleRecord, subject: &label, since };
                // A platform that does not say is no reason to reset it, nor
                // proof that a reset has helped.
                let still_bad = |check| self.still_stale(p, check != Check::Before);
                let outcome = self.shared.recovery.recover(request, still_bad).await;
                let now = clock::now();
                ask_at = now + STALE_RECHECK;
                let mut stuck = false;
                match outcome {
                    // It may also be that the platform did not answer, so this
                    // is looked at again below.
                    Outcome::AlreadyClear | Outcome::Cleared(_) => {}
                    Outcome::StillBad | Outcome::CouldNotRun => stuck = true,
                    Outcome::NotDue(wait) => {
                        ask_at = now + wait.min(ASK_WITHIN);
                        if said.due("wait", now).is_some() {
                            info!(light = %label, wait_secs = wait.as_secs(), "the next reset is not due yet");
                        }
                    }
                    Outcome::Disabled => (stuck, ask_at) = (true, now + Repeats::EVERY),
                }
                if stuck && said.due("parked", now).is_some() {
                    error!(
                        light = %label, mode = %mode,
                        "parked on a stale device record: this light is not being driven until it clears. \
                         By hand: `systemctl restart bluetooth`, or power-cycle the adapter"
                    );
                }
                if !matches!(outcome, Outcome::AlreadyClear | Outcome::Cleared(_)) {
                    let nap = ask_at.saturating_duration_since(now).clamp(Duration::from_secs(1), STALE_RECHECK);
                    self.sleep_or_asked(nap).await;
                }
            } else {
                self.sleep_or_asked((ask_at - now).min(STALE_RECHECK)).await;
            }
            if !self.still_stale(p, true).await {
                let parked_secs = clock::now().saturating_duration_since(since).as_secs();
                info!(light = %label, parked_secs, "the stale device record has cleared; reconnecting");
                return;
            }
        }
    }

    /// Run `f` on this light's [`Outage`].
    fn outage<T>(&self, f: impl FnOnce(&mut Outage) -> T) -> T {
        let mut all = self.shared.outages.lock().unwrap_or_else(|p| p.into_inner());
        f(all.entry(self.mac).or_default())
    }

    /// The light is not connected. Reset the adapter for it if it is due one
    /// (see `outage.rs`). Linux only: the reset exists only there.
    async fn check_outage(&self) {
        if !cfg!(target_os = "linux") {
            return;
        }
        let (label, recovery) = (&self.label, &self.shared.recovery);
        let now = clock::now();
        let last_heard = self.shared.heard.last(self.mac);
        let within = outage::heard_within(self.shared.scan.longest_round());
        let dark_for = recovery.dark_for(now);
        let (due, quiet, gave_up, lasted) = self.outage(|o| {
            o.not_connected(now, true);
            o.heard(last_heard, within);
            (o.reset_due(now, within, dark_for), o.quiet_due(now), o.gave_up_due(now), o.lasted(now))
        });
        let lost_secs = lasted.as_secs();
        if quiet {
            warn!(
                light = %label, lost_secs,
                "this light is not connected and is not advertising: it looks switched off, out of \
                 battery or out of range. The bridge keeps looking for it"
            );
        }
        if gave_up {
            error!(
                light = %label, lost_secs,
                "this light is still out of reach after every reset the bridge does for it. It keeps \
                 trying; check that the light is on, in range and not held by the phone app"
            );
        }
        let Some(since) = due else { return };
        let request = Request { problem: Problem::LightUnreachable, subject: label, since };
        match recovery.recover_blind(request).await {
            StepOutcome::Ran => {
                let reset = self.outage(|o| {
                    o.reset_ran(clock::now());
                    o.resets()
                });
                error!(
                    light = %label, lost_secs, reset, of = outage::MAX_RESETS,
                    "this light has been advertising for {} minutes without being reached, so the \
                     Bluetooth stack was reset for it",
                    now.saturating_duration_since(since).as_secs() / 60
                );
            }
            // Logged there. It has cost nothing, and is tried again when the
            // budget allows.
            StepOutcome::Failed => {}
            StepOutcome::NotDue(wait) => {
                if self.outage(|o| o.wait_until(clock::now() + wait.min(ASK_WITHIN))) {
                    info!(light = %label, lost_secs, wait_secs = wait.as_secs(), "this light needs a reset, which is not due yet");
                }
            }
            StepOutcome::Disabled => {
                self.outage(Outage::never_reset);
                warn!(
                    light = %label, lost_secs, mode = %recovery.mode(),
                    "this light is advertising but cannot be reached, and stale_link_recovery does not \
                     allow a reset for it. By hand: `btmgmt power off`, `btmgmt power on`"
                );
            }
        }
    }

    /// Wait until the platform lists the light. A light nobody has found yet is
    /// scanned for at the usual pace, and after an hour more slowly, until
    /// somebody asks for it.
    async fn find(&mut self, search: &mut SearchGuard) -> Found {
        let since = clock::now();
        let mut wanted_since = since;
        let mut said = false;
        loop {
            let now = clock::now();
            let missing = now.saturating_duration_since(since);
            match ble::find_scanned(&self.shared.adapter, &self.cfg.mac).await {
                Ok(Some((peripheral, name, rssi))) => {
                    if said {
                        info!(light = %self.label, missing_secs = missing.as_secs(), "found");
                    }
                    // Listed, so no scan is needed to connect to it, and one
                    // would compete with the connection. Except on Windows,
                    // which only connects to a light it has seen lately.
                    search.set(if cfg!(target_os = "linux") { Hurry::No } else { Hurry::Yes });
                    return Found { peripheral, name, rssi };
                }
                Ok(None) => {
                    let long = now.saturating_duration_since(wanted_since) >= LONG_MISSING;
                    search.set(if long { Hurry::No } else { Hurry::Yes });
                    self.check_outage().await;
                    said |= self.say_missing(missing);
                }
                Err(e) => {
                    let error = one_line(&e);
                    match self.repeats.due(&error, now) {
                        Some(unlogged) => {
                            self.said_gone = true;
                            warn!(light = %self.label, unlogged, error = %error, "cannot list the lights in range")
                        }
                        None => debug!(light = %self.label, error = %error, "cannot list the lights in range"),
                    }
                }
            }
            if self.sleep_or_asked(FIND_POLL).await {
                wanted_since = clock::now();
            }
        }
    }

    /// The light is not there: say so at once, after a minute, and then hourly.
    /// Returns whether a line was logged.
    fn say_missing(&mut self, missing: Duration) -> bool {
        let long = missing >= MISSING_AFTER;
        let kind = if long { "still not discovered" } else { "not discovered yet" };
        if self.repeats.due(kind, clock::now()).is_none() {
            return false;
        }
        self.said_gone = true;
        let mac = &self.cfg.mac;
        if long {
            warn!(light = %self.label, mac = %mac, missing_secs = missing.as_secs(), "{kind}: this light is not being driven");
        } else {
            info!(light = %self.label, mac = %mac, "{kind}: waiting for it to advertise (is it on and in range?)");
        }
        true
    }
}

/// Shows a light as stuck on the web page for as long as it lives.
struct Parked {
    status: Arc<Status>,
    mac: String,
}

impl Parked {
    fn show(status: &Arc<Status>, mac: &str) -> Self {
        status.parked(mac, true, clock::now());
        Self { status: status.clone(), mac: mac.to_string() }
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        self.status.parked(&self.mac, false, clock::now());
    }
}

/// How long to wait after `failed` attempts in a row. Every attempt takes the
/// radio away from the lights that work, so while there are any, one that keeps
/// failing is tried less and less often, in the end every 40 s or so. Pure.
fn backoff(failed: u32, others_work: bool) -> Duration {
    let doubled = if others_work { failed.saturating_sub(2).min(3) } else { 0 };
    RECONNECT_BACKOFF * 2u32.pow(doubled)
}

/// Up to 3 s that differ by light and by attempt. Pure.
fn jitter(mac: [u8; 6], attempt: u64) -> Duration {
    Duration::from_millis(u64::from(mac[5]).wrapping_mul(97).wrapping_add(attempt.wrapping_mul(211)) % 3000)
}

/// A session with one connected light.
struct Session<'a> {
    actor: &'a LightActor,
    p: &'a Peripheral,
    chars: &'a NeewerChars,
    driver: &'a Driver,
    began: Instant,
    rssi: Option<i16>,
    /// Something to read as a probe, where the platform has it.
    readable: Option<Characteristic>,
    pacer: Pacer,
    refresh: Option<Duration>,
    resends: Resends,
    last_sent: Option<LightState>,
    /// Probes failed in a row.
    failures: u32,
    link: LinkWatch,
    notify: Option<NotifyStream>,
    /// The loss of the status replies was warned about, so their return is
    /// worth a line.
    notify_warned: bool,
    status: StatusCache,
}

impl<'a> Session<'a> {
    async fn begin(
        actor: &'a LightActor,
        found: &'a Found,
        chars: &'a NeewerChars,
        driver: &'a Driver,
        (notify, notify_warned): (Option<NotifyStream>, bool),
    ) -> Self {
        let p = &found.peripheral;
        let refresh_secs = actor.shared.refresh_secs;
        let mut session = Self {
            actor,
            p,
            chars,
            driver,
            began: clock::now(),
            rssi: ble::rssi(p).await.or(found.rssi),
            readable: ble::find_readable_char(p),
            pacer: Pacer::default(),
            refresh: (refresh_secs > 0).then(|| Duration::from_secs(refresh_secs)),
            resends: Resends::default(),
            last_sent: None,
            failures: 0,
            link: LinkWatch::default(),
            notify,
            notify_warned,
            status: StatusCache::default(),
        };
        debug!(
            light = %actor.label, flush_hz = actor.shared.flush_hz, probe_secs = actor.shared.probe_secs,
            refresh_secs, probe = session.probe_kind(), rssi = ?session.rssi, "session active"
        );
        session.query_status(true).await;
        // Whatever was asked before there was a link is out of date.
        actor.wishes.clear();
        actor.shared.status.connected(&actor.cfg.mac, session.rssi, clock::now());
        session
    }

    /// What tells whether the link works.
    fn probe_kind(&self) -> &'static str {
        match (&self.readable, self.driver.mac()) {
            (Some(_), _) => "GATT read",
            (None, Some(_)) => "status write",
            (None, None) => "connection state only",
        }
    }

    /// Serve until something ends the session. A probe on a link that is going
    /// bad can hold the flushes up, for half a minute if the platform hangs;
    /// that link carries nothing anyway, and no other light waits for it.
    async fn run(mut self) -> std::result::Result<std::convert::Infallible, End> {
        let every = |period: Duration| {
            let mut tick = interval(period);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            tick
        };
        let mut flush = every(Duration::from_millis(1000 / u64::from(self.actor.shared.flush_hz.clamp(1, 1000))));
        let mut probe = every(Duration::from_secs(self.actor.shared.probe_secs.max(1)));
        let mut check = every(LINK_CHECK);
        // The first tick comes at once, before the link has settled.
        probe.tick().await;
        loop {
            tokio::select! {
                _ = flush.tick() => self.flush().await?,
                _ = probe.tick() => self.probe().await?,
                _ = check.tick() => self.check_link().await?,
                reply = next_reply(&mut self.notify) => match reply {
                    Some(data) => {
                        if let Some(reply) = log_status(&self.actor.label, &data, &mut self.status) {
                            report(&self.actor.shared.status, &self.actor.cfg.mac, &reply);
                        }
                    }
                    // Usually the link going, which the next probe finds; if it
                    // is still up, that probe subscribes again.
                    None => {
                        debug!(light = %self.actor.label, "the status reply stream ended");
                        self.notify = None;
                    }
                },
                cmd = self.actor.wishes.next() => match cmd {
                    // Hanging up on BlueZ while it is still taking stock of a new
                    // link can leave it with a stale record, and that costs every
                    // light its link. This one has just been connected anyway.
                    LightCmd::Reconnect if clock::now().saturating_duration_since(self.began) < SETTLED => {
                        info!(light = %self.actor.label, "not reconnecting: it has only just connected");
                    }
                    LightCmd::Reconnect => return Err(End::Asked),
                    LightCmd::Blink(answer) => {
                        info!(light = %self.actor.label, "blinking, as asked");
                        let blinked = self.blink().await;
                        // It shows the last of the blink now: the next flush
                        // puts back what it should be showing.
                        self.last_sent = None;
                        let failed = blinked.as_ref().err().map(one_line);
                        let _ = answer.send(blinked);
                        if let Some(e) = failed {
                            return Err(anyhow::anyhow!("blinking failed: {e}").into());
                        }
                    }
                    LightCmd::Update(new) => {
                        self.update(*new).await.context("the update did not go through")?;
                        return Err(End::Updated);
                    }
                },
            }
        }
    }

    /// Blink, so somebody can see which light this is: white and dark in turn,
    /// which shows whatever it was doing before (switched off at its own button,
    /// or on at zero brightness, included). A light the bridge is leaving alone
    /// is only switched off and on, which keeps the color it was given by hand.
    async fn blink(&mut self) -> Result<()> {
        if self.actor.desired.current().seed {
            return power_blinks(&mut self.pacer, self.p, self.chars, self.driver).await;
        }
        let cfg = &self.actor.cfg;
        let cct = cfg.cct_min + (cfg.cct_max - cfg.cct_min) / 2;
        let lit = LightState { power: true, mode: Mode::Cct, brightness: 60, cct, ..LightState::default() };
        let mut power = Some(true);
        for _ in 0..BLINKS {
            for brightness in [lit.brightness, 0] {
                self.send(&LightState { brightness, ..lit }, power.take()).await?;
                tokio::time::sleep(BLINK_STEP).await;
            }
        }
        Ok(())
    }

    /// Send the light new firmware. It gets nothing else until that is over, and
    /// no other light is searched for: a scan takes the radio away for seconds.
    /// Whatever goes wrong, the light stays on its old firmware, but it may have
    /// stopped listening, so the session ends either way.
    async fn update(&mut self, new: NewFirmware) -> Result<()> {
        let _quiet = self.actor.shared.scan.hush();
        let _truce = self.actor.shared.recovery.truce();
        let (label, mac, status) = (&self.actor.label, &self.actor.cfg.mac, &self.actor.shared.status);
        let [major, minor, patch] = new.image.version();
        status.update_begins(mac, &new.file, (major, minor, patch), new.image.size(), clock::now());
        // From here on the page follows the status.
        let _ = new.taken.send(());
        info!(
            light = %label, file = %new.file, version = %crate::status::version_text((major, minor, patch)),
            bytes = new.image.size(), rssi = ?self.rssi, "sending new firmware, as asked on the web page"
        );
        let began = clock::now();
        let mut said = 0;
        let show = |p: Progress| {
            status.update_progress(mac, p);
            if p.percent() >= said + 10 {
                said = p.percent();
                info!(light = %label, percent = said, resends = p.resends, "sending firmware");
            }
        };
        let sent = match &mut self.notify {
            Some(replies) => {
                let mut link = Link { peripheral: self.p, write: &self.chars.write, gap: FRAGMENT_GAP };
                // Not right behind the last thing it was sent.
                tokio::time::sleep(pace::MIN_GAP).await;
                match firmware::block_kind(&mut link, replies).await {
                    Ok(kind) => firmware::transfer(&mut link, replies, &new.image, kind, show).await,
                    Err(e) => Err(e),
                }
            }
            None => Err(anyhow::anyhow!("it gives no status replies, and an update is steered by them")),
        };
        let secs = clock::now().saturating_duration_since(began).as_secs();
        match &sent {
            Ok(()) => info!(light = %label, secs, "the light has all of its new firmware and is installing it"),
            Err(e) => warn!(light = %label, secs, error = %one_line(e), "the update did not go through; the light keeps its old firmware"),
        }
        let why = sent.as_ref().err().map(one_line);
        status.update_ends(mac, why.as_deref().map_or(Ok(()), Err), clock::now());
        if sent.is_ok() {
            tokio::time::sleep(INSTALLS).await;
        }
        sent
    }

    async fn write(&mut self, frame: &[u8], gap: Duration) -> Result<()> {
        self.pacer.run(gap, ble::write_command_chunked(self.p, &self.chars.write, frame)).await
    }

    /// Bring the light up to date, if it is not.
    async fn flush(&mut self) -> Result<()> {
        let desired = self.actor.desired.current();
        let now = clock::now();
        if holds_back(self.actor.desired.is_live(), now, self.actor.hold_until) {
            return Ok(());
        }
        if Some(desired) == self.last_sent {
            if self.resends.due(now) {
                trace!(light = %self.actor.label, state = %desired.summary(), "sending the state again");
                self.send(&desired, Some(desired.power)).await.context("repeating the state")?;
                self.resends.resent(&desired, self.refresh, now);
            }
            return Ok(());
        }
        let power = power_command(self.last_sent.map(|s| s.power), &desired);
        if let Some(on) = power {
            info!(light = %self.actor.label, "power {}", if on { "on" } else { "off" });
        }
        // A power-on is repeated once whatever happens. While the state keeps
        // changing there is no quiet moment for that, so it goes along here.
        let again = desired.power && self.resends.reassert_due(now);
        if desired.power {
            debug!(light = %self.actor.label, state = %desired.summary(), "flush");
        }
        self.send(&desired, power.or(again.then_some(true))).await?;
        let now = clock::now();
        match power {
            Some(true) => self.resends.powered_on(now),
            Some(false) => self.resends.powered_off(),
            None if again => self.resends.reasserted(),
            None => {}
        }
        self.last_sent = Some(desired);
        self.actor.shared.status.sent(&self.actor.cfg.mac, desired);
        self.resends.sent(&desired, self.refresh, now);
        Ok(())
    }

    /// Send a power frame, if `power` says so, and then the state, if the light
    /// is on.
    async fn send(&mut self, desired: &LightState, power: Option<bool>) -> Result<()> {
        if let Some(on) = power {
            self.write(&self.driver.power(on), pace::MIN_GAP).await.context("power write failed")?;
        }
        if !desired.power {
            return Ok(());
        }
        for (i, frame) in self.driver.apply_frames(desired).iter().enumerate() {
            let gap = if i == 0 { pace::MIN_GAP } else { pace::PIXEL_GAP };
            self.write(frame, gap).await.context("flush write failed")?;
        }
        Ok(())
    }

    /// Is the link still good?
    async fn probe(&mut self) -> Result<()> {
        let label = &self.actor.label;
        let ok = match ble::link_state(self.p).await {
            LinkState::Down => bail!("the light disconnected"),
            LinkState::Unknown(e) => {
                debug!(light = %label, error = %one_line(&e), "the platform does not say whether the light is connected");
                false
            }
            LinkState::Up => {
                self.rssi = ble::rssi(self.p).await.or(self.rssi);
                self.subscribe_again().await;
                let accepted = self.query_status(false).await;
                match &self.readable {
                    Some(c) => ble::probe_read(self.p, c, PROBE_TIMEOUT).await,
                    None => accepted,
                }
            }
        };
        let (label, probe, rssi) = (&self.actor.label, self.probe_kind(), self.rssi);
        match probe_edge(ok, self.failures, MAX_PROBE_FAILURES) {
            ProbeEdge::Healthy => {}
            ProbeEdge::Recovered { after } => {
                info!(light = %label, after_failures = after, rssi = ?rssi, "connection probe recovered");
                self.failures = 0;
            }
            ProbeEdge::Failed { failures } => {
                warn!(light = %label, failures, probe, rssi = ?rssi, "connection probe failed");
                self.failures = failures;
            }
            ProbeEdge::Dead { failures } => bail!("dead link: {failures} failed probes in a row ({probe})"),
        }
        Ok(())
    }

    /// Get the status replies back if their stream has ended on a live link.
    async fn subscribe_again(&mut self) {
        let (None, Some(notify)) = (&self.notify, &self.chars.notify) else { return };
        if let Ok(stream) = ble::subscribe_notify(self.p, notify).await {
            self.notify = Some(stream);
            if std::mem::take(&mut self.notify_warned) {
                info!(light = %self.actor.label, "status replies from this light work again");
            }
        }
    }

    /// Ask for battery and temperature, and at the start (`full`) for the
    /// firmware version and state too. Only for the log, and some lights never
    /// answer. Returns whether the platform took every query, which is the best
    /// probe there is where nothing can be read.
    async fn query_status(&mut self, full: bool) -> bool {
        let Some(mac) = self.driver.mac() else { return true };
        let mut frames = vec![queries::battery(mac), queries::temperature(mac)];
        if full {
            frames.extend([queries::version(mac), queries::state(mac)]);
            // These only answer without an address.
            if self.actor.cfg.cmd_type == 1 {
                frames.push(queries::version_direct());
            }
        }
        for frame in &frames {
            if let Err(e) = self.write(frame, QUERY_SPACING).await {
                debug!(light = %self.actor.label, error = %one_line(&e), "status query failed");
                return false;
            }
        }
        true
    }

    /// Does the kernel still have a link to the light? Writes are accepted
    /// whether it does or not, so nothing else in a session can tell.
    async fn check_link(&mut self) -> std::result::Result<(), End> {
        let reading = self.actor.shared.links.latest(self.actor.mac, clock::now(), self.began);
        let LinkEdge::Gone(gone) = self.link.observe(reading) else { return Ok(()) };
        // Only on the platform's positive word: one that does not answer is the
        // stack watchdog's business.
        match ble::link_state(self.p).await {
            LinkState::Up => Err(End::HalfClosed(gone)),
            LinkState::Down => Err(anyhow::anyhow!("the light disconnected").into()),
            LinkState::Unknown(_) => Ok(()),
        }
    }
}

/// The next status reply; waits for ever while there is no stream.
async fn next_reply(stream: &mut Option<NotifyStream>) -> Option<Vec<u8>> {
    match stream {
        Some(stream) => stream.next().await.map(|n| n.value),
        None => std::future::pending().await,
    }
}

/// Whether a session should send nothing yet. Until the console's first packet,
/// a light's state is only where it started: a warm white at a fresh start, or
/// what the last run left, which can be hours old. A light that is still
/// connected would flash it. So it is held back until the deadline
/// ([`crate::bridge::PACKET_GRACE`] after the start). Pure.
fn holds_back(live: bool, now: Instant, hold_until: Instant) -> bool {
    !live && now < hold_until
}

/// When the periodic refresh (`[ble] refresh_secs`) should next repeat an
/// unchanged state, if ever. Pure.
///
/// - On, in a steady mode: yes. It also puts right a light switched off at its
///   own button.
/// - An effect or a pixel animation: no, a repeat restarts it.
/// - Off because the failsafe said so: yes, as a power-off.
/// - Left alone (`power_on_connect = false`, no ArtNet yet): no.
fn next_refresh(desired: &LightState, refresh: Option<Duration>, now: Instant) -> Option<Instant> {
    let every = refresh?;
    let wanted = if desired.power { is_steady(desired.mode) } else { !desired.seed };
    if wanted {
        now.checked_add(every)
    } else {
        None
    }
}

/// When an unchanged state is sent again: once after a power-on
/// ([`REASSERT_AFTER`]), and with every refresh ([`next_refresh`]). Kept apart,
/// so a change right after the power-on does not cancel the first.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Resends {
    reassert_at: Option<Instant>,
    refresh_at: Option<Instant>,
}

impl Resends {
    /// A power-on went out.
    fn powered_on(&mut self, now: Instant) {
        self.reassert_at = now.checked_add(REASSERT_AFTER);
    }
    /// A power-off went out: nothing to repeat for a light that is off.
    fn powered_off(&mut self) {
        self.reassert_at = None;
    }
    /// The power-on has been repeated.
    fn reasserted(&mut self) {
        self.reassert_at = None;
    }
    fn reassert_due(&self, now: Instant) -> bool {
        self.reassert_at.is_some_and(|t| now >= t)
    }
    /// A new state was sent.
    fn sent(&mut self, desired: &LightState, refresh: Option<Duration>, now: Instant) {
        self.refresh_at = next_refresh(desired, refresh, now);
    }
    fn due(&self, now: Instant) -> bool {
        self.reassert_due(now) || self.refresh_at.is_some_and(|t| now >= t)
    }
    /// The unchanged state was sent again at `now`.
    fn resent(&mut self, desired: &LightState, refresh: Option<Duration>, now: Instant) {
        if self.reassert_due(now) {
            self.reasserted();
        }
        self.refresh_at = next_refresh(desired, refresh, now);
    }
}

/// Whether resending this mode's frame leaves the light looking the same. An
/// exhaustive match on purpose: a new mode must be decided here, not default
/// into being resent.
fn is_steady(mode: Mode) -> bool {
    match mode {
        Mode::Cct | Mode::Hsi | Mode::Xy | Mode::Rgbcw => true,
        Mode::Fx | Mode::Pixel => false,
    }
}

/// What one connection probe means for the session. A value of its own so every
/// failure that is warned about also gets its recovery line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeEdge {
    /// Passed, and nothing was outstanding.
    Healthy,
    /// Passed after this many failures.
    Recovered { after: u32 },
    /// Failed, this many times in a row, still under the limit.
    Failed { failures: u32 },
    /// Failed, and that is the limit.
    Dead { failures: u32 },
}

/// Decide one probe tick. Pure. `failures` is the count BEFORE this probe.
fn probe_edge(conn_ok: bool, failures: u32, max: u32) -> ProbeEdge {
    if conn_ok {
        if failures > 0 {
            ProbeEdge::Recovered { after: failures }
        } else {
            ProbeEdge::Healthy
        }
    } else {
        let failures = failures.saturating_add(1);
        if failures >= max {
            ProbeEdge::Dead { failures }
        } else {
            ProbeEdge::Failed { failures }
        }
    }
}

/// The power frame, if any, that goes with a change of state. `prev` is the power
/// last sent in this session, `None` if nothing was yet: a light that reconnects
/// may have been switched off and on meanwhile. Pure.
///
/// A passive seed (`power_on_connect = false` before any ArtNet) never gets a
/// frame. An off that DMX or the failsafe asked for does, also when it is the
/// first thing sent.
fn power_command(prev: Option<bool>, desired: &LightState) -> Option<bool> {
    let wanted = desired.power || !desired.seed;
    (wanted && prev != Some(desired.power)).then_some(desired.power)
}

/// The last status values, so only changes are logged at `info`.
#[derive(Default)]
struct StatusCache {
    battery: Option<u8>,
    temp_c: Option<i16>,
    version: Option<(u8, u8, u8)>,
    external: bool,
}

impl StatusCache {
    /// Take a reply in. Returns whether it says something new.
    fn is_news(&mut self, reply: &Reply) -> bool {
        match *reply {
            // One or the other: a light on mains power reports no charge.
            Reply::Battery { percent } => {
                self.external = false;
                self.battery.replace(percent) != Some(percent)
            }
            Reply::ExternalPower { .. } => {
                self.battery = None;
                !std::mem::replace(&mut self.external, true)
            }
            Reply::Temperature { celsius } => self.temp_c.replace(celsius) != Some(celsius),
            Reply::Version { major, minor, patch, .. } => {
                let v = (major, minor, patch);
                self.version.replace(v) != Some(v)
            }
            Reply::Power { .. } | Reply::State { .. } => true,
        }
    }
}

/// How long a blink shows light, and then dark; and how many times.
const BLINK_STEP: Duration = Duration::from_millis(500);
const BLINKS: usize = 3;

/// Blink a light by switching it off and on, ending on: it keeps its color.
pub async fn blink_power(p: &Peripheral, chars: &NeewerChars, driver: &Driver) -> Result<()> {
    power_blinks(&mut Pacer::default(), p, chars, driver).await
}

async fn power_blinks(pacer: &mut Pacer, p: &Peripheral, chars: &NeewerChars, driver: &Driver) -> Result<()> {
    for _ in 0..BLINKS {
        for on in [false, true] {
            let frame = driver.power(on);
            pacer.run(pace::MIN_GAP, ble::write_command_chunked(p, &chars.write, &frame)).await?;
            tokio::time::sleep(BLINK_STEP).await;
        }
    }
    Ok(())
}

/// Pass what a light said about itself on to the web page.
fn report(status: &Status, mac: &str, reply: &Reply) {
    match *reply {
        Reply::Battery { percent } => status.battery(mac, percent),
        Reply::ExternalPower { .. } => status.external_power(mac),
        Reply::Temperature { celsius } => status.temperature(mac, celsius),
        Reply::Version { major, minor, patch, .. } => status.firmware(mac, (major, minor, patch), clock::now()),
        Reply::Power { .. } | Reply::State { .. } => {}
    }
}

/// Log one status reply: at `info` if it says something new. Returns it, if it
/// was one.
fn log_status(label: &str, data: &[u8], cache: &mut StatusCache) -> Option<Reply> {
    let Some(reply) = replies::parse(data) else {
        debug!(light = %label, data = %ble::hexstr(data), "notify (undecoded)");
        return None;
    };
    if cache.is_news(&reply) {
        info!(light = %label, status = %reply.summary(), "status");
    } else {
        debug!(light = %label, status = %reply.summary(), "status (unchanged)");
    }
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(power: bool, seed: bool) -> LightState {
        LightState { power, seed, ..LightState::default() }
    }

    #[test]
    fn the_refresh_covers_steady_states_and_active_offs_only() {
        let t0 = Instant::now();
        let five = Some(Duration::from_secs(5));
        let in5 = Some(t0 + Duration::from_secs(5));
        let with = |mode| LightState { power: true, mode, ..LightState::default() };
        // A steady state is refreshed every interval...
        for mode in [Mode::Cct, Mode::Hsi, Mode::Xy, Mode::Rgbcw] {
            assert_eq!(next_refresh(&with(mode), five, t0), in5, "{mode:?}");
        }
        // ...an effect or a pixel animation is not: a resend restarts it.
        for mode in [Mode::Fx, Mode::Pixel] {
            assert_eq!(next_refresh(&with(mode), five, t0), None, "{mode:?}");
        }
        // A blacked-out light (brightness 0, still powered) IS refreshed: that
        // is exactly openHAB's "off" that got lost on 11-10.
        let dark = LightState { brightness: 0, ..with(Mode::Hsi) };
        assert_eq!(next_refresh(&dark, five, t0), in5);
        // An active off (poweroff failsafe) is refreshed — as a power-off frame.
        let off = LightState { power: false, ..with(Mode::Hsi) };
        assert_eq!(next_refresh(&off, five, t0), in5);
        // The passive seed of a power_on_connect = false light never is.
        assert_eq!(next_refresh(&state(false, true), five, t0), None);
        // refresh_secs = 0: nothing.
        assert_eq!(next_refresh(&with(Mode::Hsi), None, t0), None);
        // The largest allowed interval does not overflow the clock.
        let max = Some(Duration::from_secs(crate::config::MAX_REFRESH_SECS));
        assert!(next_refresh(&with(Mode::Hsi), max, t0).is_some());
    }

    #[test]
    fn a_change_right_after_power_on_does_not_cancel_the_reassert() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let fx = LightState { power: true, mode: Mode::Fx, ..LightState::default() };
        let hsi = LightState { power: true, mode: Mode::Hsi, ..LightState::default() };
        let five = Some(Duration::from_secs(5));

        // Reconnect: power-on + a steady state, then DMX switches to an effect
        // 200 ms later. The effect is never refreshed, but the one resend a
        // second after power-on must still happen.
        let mut r = Resends::default();
        r.powered_on(t0);
        r.sent(&hsi, five, t0);
        r.sent(&fx, five, t0 + ms(200));
        assert!(!r.due(t0 + ms(999)));
        assert!(r.due(t0 + REASSERT_AFTER));
        r.resent(&fx, five, t0 + REASSERT_AFTER);
        // ...once only.
        assert!(!r.due(t0 + Duration::from_secs(60)));

        // A steady state: the reassert at 1 s, then the refresh every 5 s.
        let mut r = Resends::default();
        r.powered_on(t0);
        r.sent(&hsi, five, t0);
        assert!(r.due(t0 + REASSERT_AFTER));
        r.resent(&hsi, five, t0 + REASSERT_AFTER);
        assert!(!r.due(t0 + REASSERT_AFTER + ms(4999)));
        assert!(r.due(t0 + REASSERT_AFTER + Duration::from_secs(5)));

        // Powered off before the reassert came due: nothing to reassert.
        let off = LightState { power: false, ..hsi };
        let mut r = Resends::default();
        r.powered_on(t0);
        r.powered_off();
        r.sent(&off, None, t0 + ms(100));
        assert!(!r.due(t0 + Duration::from_secs(10)));
    }

    #[test]
    fn a_power_on_is_repeated_even_while_the_state_never_stands_still() {
        // A running effect changes the state with every flush, so there is no
        // unchanged state to send again. The power-on is due all the same.
        let t0 = Instant::now();
        let hsi = LightState { power: true, mode: Mode::Hsi, ..LightState::default() };
        let mut r = Resends::default();
        r.powered_on(t0);
        let mut repeats = 0;
        for ms in (67..10_000).step_by(67) {
            let now = t0 + Duration::from_millis(ms);
            if r.reassert_due(now) {
                r.reasserted();
                repeats += 1;
                assert!(now >= t0 + REASSERT_AFTER);
            }
            r.sent(&hsi, Some(Duration::from_secs(5)), now);
        }
        assert_eq!(repeats, 1);
    }

    #[test]
    fn nothing_is_sent_before_the_consoles_first_packet_for_a_moment() {
        let t0 = Instant::now();
        let until = t0 + Duration::from_secs(4);
        assert!(holds_back(false, t0, until));
        // The first packet ends it, even one that asks for the same state.
        assert!(!holds_back(true, t0, until));
        // No console at all: the light gets where it started from.
        assert!(!holds_back(false, until, until));
    }

    #[test]
    fn a_light_that_keeps_failing_leaves_the_radio_to_those_that_work() {
        let secs = |others_work| [1, 2, 3, 4, 5, 6, 1000, u32::MAX].map(|failed| backoff(failed, others_work).as_secs());
        assert_eq!(secs(true), [4, 4, 8, 16, 32, 32, 32, 32]);
        assert_eq!(secs(false), [4; 8], "with none that work there is nothing to spare");
    }

    #[test]
    fn lights_do_not_reconnect_in_step() {
        let a = [0, 0, 0, 0, 0, 0x1B];
        let b = [0, 0, 0, 0, 0, 0x7C];
        assert_ne!(jitter(a, 1), jitter(b, 1));
        assert_ne!(jitter(a, 1), jitter(a, 2));
        for attempt in [0, 1, 1000, u64::MAX] {
            assert!(jitter([0xFF; 6], attempt) < Duration::from_secs(3));
        }
    }

    #[test]
    fn a_light_plugged_in_a_second_time_is_logged_again() {
        let mut c = StatusCache::default();
        let mains = Reply::ExternalPower { raw: 0xF0 };
        assert!(c.is_news(&mains));
        assert!(!c.is_news(&mains));
        assert!(c.is_news(&Reply::Battery { percent: 80 }), "unplugged");
        assert!(!c.is_news(&Reply::Battery { percent: 80 }));
        assert!(c.is_news(&mains), "and back on mains");
        assert!(c.is_news(&Reply::Battery { percent: 80 }), "at the same charge as before");
        assert!(c.is_news(&Reply::Temperature { celsius: 30 }));
        assert!(!c.is_news(&Reply::Temperature { celsius: 30 }));
    }

    #[test]
    fn power_on_is_sent_on_first_flush_and_transitions_only() {
        // First flush of a power_on_connect = true seed (or any on state).
        assert_eq!(power_command(None, &state(true, false)), Some(true));
        // Unchanged on → nothing (the flush loop's skip already handles equal
        // states; this guards the case where only non-power fields changed).
        assert_eq!(power_command(Some(true), &state(true, false)), None);
        // Off → on transition (DMX resuming after a poweroff failsafe).
        assert_eq!(power_command(Some(false), &state(true, false)), Some(true));
    }

    #[test]
    fn passive_seed_off_sends_nothing() {
        // power_on_connect = false: the pre-ArtNet baseline must not touch the
        // light's power, or it would switch off one that was turned on by hand.
        assert_eq!(power_command(None, &state(false, true)), None);
        // ...and stays silent however often the seed state is re-examined
        // (e.g. after a blackout failsafe mutated only its brightness).
        assert_eq!(power_command(Some(false), &state(false, true)), None);
    }

    #[test]
    fn active_off_is_sent_even_on_first_flush() {
        // The poweroff failsafe fired while this light was disconnected; on
        // reconnect the first flushed state is an ACTIVE off (seed = false)
        // and the off frame must go out — this is the corner that forbids a
        // plain "only send off on an observed on→off transition" rule.
        assert_eq!(power_command(None, &state(false, false)), Some(false));
        // On → off transition (failsafe firing mid-session).
        assert_eq!(power_command(Some(true), &state(false, false)), Some(false));
        // Already sent off → don't repeat.
        assert_eq!(power_command(Some(false), &state(false, false)), None);
    }

    #[test]
    fn probe_edge_announces_recovery_as_well_as_failure() {
        use ProbeEdge::*;
        // Healthy link, nothing outstanding — silent.
        assert_eq!(probe_edge(true, 0, MAX_PROBE_FAILURES), Healthy);
        // A blip that clears is said too: the warning before it must not be left
        // standing.
        assert_eq!(probe_edge(true, 1, MAX_PROBE_FAILURES), Recovered { after: 1 });
        assert_eq!(probe_edge(true, 2, MAX_PROBE_FAILURES), Recovered { after: 2 });
        // Failures accumulate; the count reported is AFTER this probe.
        assert_eq!(probe_edge(false, 0, MAX_PROBE_FAILURES), Failed { failures: 1 });
        assert_eq!(probe_edge(false, 1, MAX_PROBE_FAILURES), Failed { failures: 2 });
        // Reaching the limit is fatal to the session (inclusive).
        assert_eq!(probe_edge(false, 2, MAX_PROBE_FAILURES), Dead { failures: 3 });
        assert_eq!(probe_edge(false, 9, MAX_PROBE_FAILURES), Dead { failures: 10 });
        // A one-probe limit is dead on the first miss, not "failed then dead".
        assert_eq!(probe_edge(false, 0, 1), Dead { failures: 1 });
        // Saturates rather than wrapping if the count is ever absurd.
        assert_eq!(probe_edge(false, u32::MAX, MAX_PROBE_FAILURES), Dead { failures: u32::MAX });

        // Walk a full miss → miss → recover → miss cycle and confirm the loop's
        // bookkeeping: without a Recovered edge that resets the count, a second
        // blip would be reported as the third failure and kill a healthy link.
        let mut failures = 0u32;
        let mut seen = Vec::new();
        for ok in [true, false, false, true, false, true] {
            let e = probe_edge(ok, failures, MAX_PROBE_FAILURES);
            match e {
                Recovered { .. } => failures = 0,
                Failed { failures: n } => failures = n,
                Dead { .. } | Healthy => {}
            }
            seen.push(e);
        }
        assert_eq!(
            seen,
            vec![
                Healthy,
                Failed { failures: 1 },
                Failed { failures: 2 },
                Recovered { after: 2 },
                Failed { failures: 1 },
                Recovered { after: 1 },
            ]
        );
    }

    #[test]
    fn mapped_dmx_states_are_never_seeds() {
        // map_dmx output must always be an active state, or a DMX-driven light
        // could be mistaken for a hands-off seed.
        let st = crate::profile::map_dmx(
            Profile::Rgb,
            &[255, 0, 0],
            crate::profile::CctRange::default(),
        );
        assert!(!st.seed);
        assert!(st.power);
    }
}
