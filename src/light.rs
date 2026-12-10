//! Per-light BLE actor. One of these runs as a tokio task for each configured
//! light, keyed by MAC. It owns that light's whole lifecycle:
//!
//! - discover (from the shared scan) → connect → verify Neewer GATT,
//! - power on (if configured),
//! - **coalescing flush:** at `flush_hz`, send the latest desired `LightState`
//!   only if it changed (handles the ArtNet-44Hz → BLE rate mismatch),
//! - **liveness:** a probe every `probe_secs`. These lights give no write ACK
//!   (write-without-response), so an unprobed half-dead link would look healthy
//!   forever — NeewerLite's stale-session lesson. Where the platform exposes a
//!   readable characteristic (Windows) the probe is a cheap GATT read, answered by
//!   the light's radio, so a healthy light stays connected with zero churn. BlueZ
//!   exports nothing readable for these fixtures, so there the probe can only be
//!   whether the platform accepts the status queries, which proves little: a dead
//!   controller still accepts writes. That case is caught per adapter, not per
//!   light (`controller.rs`). Three consecutive misses — or a reported disconnect
//!   — means a dead link and we reconnect. A stuck/unresponsive fixture has TWO distinct causes
//!   (both seen live on hardware): a **weak-RF link** (drops or
//!   won't connect at −90 dBm and below; moving it closer + this reconnect loop
//!   recovers it) and a genuine **firmware WEDGE** (the fixture stays dead even
//!   with the adapter touching it; ONLY a physical power-cycle clears it — RF
//!   proximity and reflashing do not). The bridge deliberately does NOT try to
//!   auto-detect the wedge: an earlier notify-silence detector false-positived and
//!   aggressively recycled healthy links, and a real wedge needs human action
//!   (power-cycle) anyway. Distinguish them by whether proximity recovers it.
//! - status reads (battery/temperature/firmware/state) alongside each probe, purely
//!   as logged telemetry — a light without notify is still fully controllable.
//! - reconnect with jittered backoff (de-syncs the fleet), indefinitely.
//! - **stale platform records:** a disconnect the OS stack never answers means
//!   its record of the light is stale (reported connected, no link — BlueZ does
//!   this; see `recovery.rs`). Retrying would leak one D-Bus reply slot per
//!   attempt until the whole session is refused, which is how the fleet went
//!   dark for four days in 2026-09. So the hang is detected once, handed to the
//!   fleet-wide recovery gate, and the light is parked off the bus until the
//!   record clears — see [`LightActor::stale_link`].
//!
//!   The same parking serves a record proven stale from below: the kernel has
//!   had no working link to a light for [`HALF_CLOSED_AFTER`] while the
//!   platform still reports it connected (a short controller stall left two
//!   lights that way on 2026-12-09) — see [`LinkWatch`]. That one goes straight
//!   to the gate, without a disconnect the platform could leave unanswered.
//!
//! - **a light that stays lost:** one that was connected and has not come back
//!   for [`LOST_RESET_AFTER`] gets an adapter reset, and one more later, for
//!   faults no other check can name — see [`Outage`].
//!
//! Because binding is by MAC and the actor exists for the whole process
//! lifetime, the DMX→light mapping is stable regardless of power-on/discovery
//! order — a light that's currently absent simply keeps retrying.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use btleplug::api::Characteristic;
use btleplug::platform::{Adapter, Peripheral};
use futures::StreamExt;
use tokio::sync::watch;
use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, error, info, trace, warn};

use crate::ble::{self, DisconnectOutcome, NeewerChars};
use crate::config::{parse_mac, LightCfg};
use crate::controller::{KernelLinks, LinkReading, LinkView, BT_DISCONN};
use crate::driver::Driver;
use crate::profile::Profile;
use crate::protocol::replies::{self, Reply};
use crate::protocol::{queries, LightState, Mode};
use crate::recovery::{Outcome, Problem, RecoveryMode, StaleLinkRecovery, Step, StepOutcome};
use crate::scan::ScanCoordinator;

/// How long a light may be heard advertising without getting in before the
/// bridge resets the adapter for it. Longer than any outage the weakest link here has
/// recovered from by itself (the TL21C's longest ordinary ones were 31 and 34
/// minutes, 2026-11-12, so a reset at 20 costs it one at worst), far shorter
/// than the faults that never cleared on their own: the TL21C locked out for 3
/// days on 2026-11-07 and for 18 days from 11-13, the TL97C for 2 days from
/// 11-29.
pub const LOST_RESET_AFTER: Duration = Duration::from_secs(20 * 60);
/// How long after the first reset the second one runs, if the light is still
/// not back.
pub const LOST_RESET_AGAIN: Duration = Duration::from_secs(2 * 3600);
/// Resets per outage. A light that can be heard but never gets in (out at the
/// edge of range, say) costs the others two short drops and then nothing more.
pub const LOST_MAX_RESETS: u32 = 2;
/// After a reset was refused as too soon, how long before asking again.
const LOST_RETRY: Duration = Duration::from_secs(30);

/// One light's outage, for the reset of a light that stays lost.
///
/// Every check in the bridge names a fault it can prove: a stale record, a
/// scan that cannot start, a stalled, deaf or stuck controller. Twice a light
/// stayed unreachable for days while the others worked and none of them could
/// say why (2026-11-07, and 11-13 until the stuck discovery was understood).
/// An adapter power-cycle resets everything below BlueZ, so a light that is
/// being heard advertising and has not got in for [`LOST_RESET_AFTER`] gets
/// one, and another
/// [`LOST_RESET_AGAIN`] later (a bluetoothd restart, in `auto`), and then no
/// more until it comes back. Each drops the other lights for a few seconds;
/// they hold what they show and reconnect.
///
/// A light that has gone quiet (switched off, battery flat, carried out of
/// range) is not the stack's fault, and a reset would only drop the others
/// for nothing: it gets one line in the log and no reset, however long it
/// stays away. "Heard" is the controller's own advertising reports
/// ([`crate::controller::Heard`]), taken while the bridge scans for it. That
/// is also why a light that has not connected since the bridge started counts:
/// after a reboot or an upgrade a light that is advertising but cannot get in
/// is exactly the case this is for, and one that is off is never heard.
/// (1.11.0 counted only lights connected earlier in the process.)
///
/// Kept per MAC in [`Outages`], which outlives the bridge's in-process
/// restarts, so a restart does not hand a lost light a fresh budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outage {
    /// Since when it has not been connected (or since the bridge started);
    /// `None` while connected.
    pub since: Option<Instant>,
    /// When it was first heard advertising during this outage.
    pub heard_from: Option<Instant>,
    /// The line saying it has gone quiet has been logged.
    pub quiet_noted: bool,
    /// Resets run for this outage.
    pub resets: u32,
    /// When the last one ran, or was last refused.
    pub last: Option<Instant>,
    /// No reset before this (one was refused as too soon).
    pub not_before: Option<Instant>,
    /// The line saying the bridge has stopped resetting for this outage has
    /// been logged.
    pub gave_up: bool,
}

/// Every light's [`Outage`], by normalised MAC, for the life of the process.
pub type Outages = Arc<std::sync::Mutex<HashMap<String, Outage>>>;

impl Outage {
    /// The light is connected. Returns the outage that ended, if one was
    /// running.
    pub fn connected(&mut self) -> Option<Outage> {
        let ended = self.since.is_some().then_some(*self);
        *self = Outage::default();
        ended
    }

    /// The light is not connected at `now`: an outage starts, if none is
    /// running.
    pub fn not_connected(&mut self, now: Instant) {
        if self.since.is_none() {
            self.since = Some(now);
        }
    }

    /// The light was last heard advertising at `at` (from the controller's
    /// reports): if that is during this outage and the first time, note it.
    pub fn heard(&mut self, at: Option<Instant>) {
        if let (Some(since), Some(at), None) = (self.since, at, self.heard_from) {
            if at >= since {
                self.heard_from = Some(at);
            }
        }
    }

    /// The number (1-based) of the reset due at `now`, if one is: only for a
    /// light heard advertising, [`LOST_RESET_AFTER`] after it was first heard.
    /// Pure.
    pub fn reset_due(&self, now: Instant) -> Option<u32> {
        let heard_from = self.heard_from?;
        if self.resets >= LOST_MAX_RESETS || self.not_before.is_some_and(|t| now < t) {
            return None;
        }
        let (from, wait) = match self.last {
            Some(last) if self.resets > 0 => (last, LOST_RESET_AGAIN),
            _ => (heard_from, LOST_RESET_AFTER),
        };
        (now.saturating_duration_since(from) >= wait).then_some(self.resets + 1)
    }

    /// Whether to say, once, that the light has been gone [`LOST_RESET_AFTER`]
    /// without being heard. Pure.
    pub fn quiet_due(&self, now: Instant) -> bool {
        self.heard_from.is_none()
            && !self.quiet_noted
            && self.since.is_some_and(|t| now.saturating_duration_since(t) >= LOST_RESET_AFTER)
    }

    /// Whether every reset has been spent and the last one has had its time,
    /// so the bridge says once that it has stopped. Pure.
    pub fn spent(&self, now: Instant) -> bool {
        self.since.is_some()
            && !self.gave_up
            && self.resets >= LOST_MAX_RESETS
            && self.last.is_some_and(|t| now.saturating_duration_since(t) >= LOST_RESET_AGAIN)
    }
}

/// How long the kernel may hold no working link to a light whose session is
/// live, and which the platform still reports connected, before the platform's
/// record counts as stale. A link the kernel is closing normally is gone within
/// the link's supervision timeout (4 s for these lights; the most the standard
/// allows is 32 s), and a record the kernel has already reaped is corrected by
/// BlueZ within milliseconds. On 2026-12-09 the state outlived both by hours.
pub const HALF_CLOSED_AFTER: Duration = Duration::from_secs(30);
/// How often a session compares the kernel's view of its link with the
/// platform's. Free: it reads the list the controller check keeps.
const LINK_CHECK: Duration = Duration::from_secs(5);

/// What one reading of the kernel's connection list means for a session. See
/// [`LinkWatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkEdge {
    /// The kernel has a working link to the light, or nothing says otherwise.
    Fine,
    /// No working link in the kernel since a while back, not long enough yet.
    Doubtful,
    /// No working link in the kernel for `down_for`: the platform's "connected"
    /// is stale.
    Gone { down_for: Duration, state: Option<u16> },
}

/// Turns the kernel's readings of one session's link into a verdict. Pure: the
/// readings carry their own time, and only a NEW reading moves it, so a light
/// that checks twice between two reads is not counted twice. A reading that is
/// missing (too old, unreadable, off Linux) neither starts nor ends a run, the
/// same rule the adapter presence check follows.
#[derive(Debug, Default)]
struct LinkWatch {
    down_since: Option<Instant>,
    last_at: Option<Instant>,
}

impl LinkWatch {
    fn observe(&mut self, reading: Option<LinkReading>, limit: Duration) -> LinkEdge {
        let unchanged = if self.down_since.is_some() { LinkEdge::Doubtful } else { LinkEdge::Fine };
        let Some(r) = reading else { return unchanged };
        if self.last_at.is_some_and(|t| r.at <= t) {
            return unchanged;
        }
        self.last_at = Some(r.at);
        match r.view {
            LinkView::Up => {
                self.down_since = None;
                LinkEdge::Fine
            }
            LinkView::Down { state } => {
                let since = *self.down_since.get_or_insert(r.at);
                let down_for = r.at.saturating_duration_since(since);
                if down_for >= limit {
                    LinkEdge::Gone { down_for, state }
                } else {
                    LinkEdge::Doubtful
                }
            }
        }
    }
}

/// Why a session ended with the light's platform record stale: the kernel had
/// no working link to it while the platform still reported it connected, so
/// every command went nowhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HalfClosed {
    pub down_for: Duration,
    /// The kernel's state for the link, or `None` when it held none at all.
    pub state: Option<u16>,
}

impl std::fmt::Display for HalfClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let link = match self.state {
            None => "holds no connection to it at all".to_string(),
            Some(BT_DISCONN) => "has its connection stuck closing".to_string(),
            Some(s) => format!("has its connection in state {s}"),
        };
        write!(
            f,
            "the kernel {link} and has carried nothing to it for {} s, while the platform still \
             reports it connected",
            self.down_for.as_secs()
        )
    }
}

impl std::error::Error for HalfClosed {}

/// Whether a light's platform record is still stale: the platform says
/// connected, and the kernel does not hold a working link to it. With no
/// kernel reading to go by (off Linux, unreadable) the platform's word stands,
/// as it did before 1.11.2. Pure.
fn record_stale(platform_connected: bool, kernel: Option<LinkView>) -> bool {
    platform_connected && kernel != Some(LinkView::Up)
}

/// What made a light's platform record stale (it decides the log line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stale {
    /// A disconnect went unanswered, twice.
    DisconnectHung,
    /// The kernel has no working link while the platform says connected.
    KernelLinkGone,
}

/// Which step reset number `n` takes: the adapter power-cycle first, then in
/// `auto` the daemon restart. Pure.
pub fn lost_reset_step(mode: RecoveryMode, n: u32) -> Step {
    match mode {
        RecoveryMode::Auto if n >= 2 => Step::RestartDaemon,
        _ => Step::CycleAdapter,
    }
}

/// How long to wait before the next write so it lands at least `gap` after
/// the previous one (`last`), see [`MIN_WRITE_GAP`]. Pure, so the spacing is
/// tested without a clock.
fn pace_delay(last: Option<Instant>, now: Instant, gap: Duration) -> Duration {
    match last {
        Some(t) => (t + gap).saturating_duration_since(now),
        None => Duration::ZERO,
    }
}

/// Spaces the writes of one session (see [`MIN_WRITE_GAP`]).
#[derive(Default)]
struct Pacer {
    last: Option<Instant>,
}

impl Pacer {
    /// Write one frame, no sooner than `gap` after the previous write.
    async fn write(&mut self, p: &Peripheral, write: &Characteristic, frame: &[u8], gap: Duration) -> Result<()> {
        let wait = pace_delay(self.last, Instant::now(), gap);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        let r = ble::write_command_chunked(p, write, frame).await;
        self.last = Some(Instant::now());
        r
    }
}

/// When the periodic refresh (`[ble] refresh_secs`) should next resend an
/// unchanged state, or `None`.
///
/// - A powered light in a steady mode: power-on and the state frame, so a lost
///   frame, or a light switched off at its own button, is put right.
/// - An effect or pixel animation: never — a resend restarts the animation.
///   (Those still get the one resend after a power-on, [`REASSERT_AFTER`].)
/// - An active off (the poweroff failsafe): the power-off frame.
/// - The passive seed of a `power_on_connect = false` light: never; the bridge
///   must not touch that light until the console says something.
fn next_refresh(desired: &LightState, refresh: Option<Duration>, now: Instant) -> Option<Instant> {
    let every = refresh?;
    let wanted = if desired.power { is_steady(desired.mode) } else { !desired.seed };
    if wanted {
        now.checked_add(every)
    } else {
        None
    }
}

/// When the flush loop sends an unchanged state again: the one resend after a
/// power-on ([`REASSERT_AFTER`]) and the periodic refresh ([`next_refresh`]),
/// kept apart so a DMX change in the second after a power-on does not cancel
/// the first (it only reschedules the refresh).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Resends {
    reassert_at: Option<Instant>,
    refresh_at: Option<Instant>,
}

impl Resends {
    /// A power-on frame went out.
    fn powered_on(&mut self, now: Instant) {
        self.reassert_at = now.checked_add(REASSERT_AFTER);
    }
    /// A power-off frame went out: nothing to reassert for a light that is off.
    fn powered_off(&mut self) {
        self.reassert_at = None;
    }
    /// A new state was sent.
    fn sent(&mut self, desired: &LightState, refresh: Option<Duration>, now: Instant) {
        self.refresh_at = next_refresh(desired, refresh, now);
    }
    fn due(&self, now: Instant) -> bool {
        self.reassert_at.is_some_and(|t| now >= t) || self.refresh_at.is_some_and(|t| now >= t)
    }
    /// The unchanged state was resent at `now`.
    fn resent(&mut self, desired: &LightState, refresh: Option<Duration>, now: Instant) {
        if self.reassert_at.is_some_and(|t| now >= t) {
            self.reassert_at = None;
        }
        self.refresh_at = next_refresh(desired, refresh, now);
    }
}

/// Send the current state again: its power frame, then (if powered) its state
/// frames, each paced like any other write.
async fn resend(
    pacer: &mut Pacer,
    p: &Peripheral,
    write: &Characteristic,
    driver: &Driver,
    desired: &LightState,
) -> Result<()> {
    pacer
        .write(p, write, &driver.power(desired.power), MIN_WRITE_GAP)
        .await
        .map_err(|e| anyhow::anyhow!("resend failed: {e:#}"))?;
    if desired.power {
        send_state(pacer, p, write, driver, desired).await?;
    }
    Ok(())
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

/// Whether the flush loop should still hold back the startup baseline.
///
/// At a fresh start every light's state is the baseline (3200K @ 50 %) until
/// the first ArtNet packet for it arrives. A light that is already connected
/// when the bridge starts (a service restart or an upgrade does not drop the
/// links) used to get that baseline before the console's state, a visible flash
/// of warm white, when the room was meant to be dark. So the baseline is held
/// back until `hold`'s deadline ([`crate::bridge::BASELINE_GRACE`] after the
/// start) unless something replaces it first. With no ArtNet at all the light
/// still gets the baseline, just a few seconds later.
fn holding_baseline(hold: Option<(LightState, Instant)>, desired: &LightState, now: Instant) -> bool {
    matches!(hold, Some((baseline, until)) if *desired == baseline && now < until)
}

/// Whether a rate-limited repeat is due: nothing reported yet, or `every` has
/// elapsed since the last report. `now` is a parameter rather than read inside,
/// so the throttle is testable without sleeping — the same convention `Merger`
/// follows. Uses `duration_since`, which saturates instead of panicking if the
/// clock ever appears to run backwards.
fn report_due(last: Option<Instant>, now: Instant, every: Duration) -> bool {
    last.is_none_or(|t| now.duration_since(t) >= every)
}

/// What one connection-health probe means for the session.
///
/// Split out as a value for the same reason [`crate::bridge`]'s `FailsafeEdge`
/// is: it makes the RECOVERY edge explicit and testable without a clock, a
/// subscriber or a live link. Every failure below warns, but the recovery used
/// to log at `debug` — so at the default `info` level a blip that cleared after
/// one or two misses left a "connection probe failed" warning standing with
/// nothing after it, on exactly the marginal-RSSI fixtures where it fires most.
/// That is the same latched-warning-without-a-release-line defect the failsafe
/// had; naming the edge is what stops it coming back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeEdge {
    /// Probe passed and nothing was outstanding — silent.
    Healthy,
    /// Probe passed after `after` consecutive failures — announce the recovery.
    Recovered { after: u32 },
    /// Probe failed; `failures` consecutive so far, still under the limit.
    Failed { failures: u32 },
    /// Probe failed and reached the limit — the link is dead, recycle it.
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

/// How long a liveness probe may take before it counts as a failure (§5).
const PROBE_TIMEOUT: Duration = Duration::from_secs(12);
/// Consecutive probe failures before we declare the *link* dead and recycle. A
/// real dead link (weak signal / gone) fails the probe, a merely-idle one does not.
const MAX_PROBE_FAILURES: u32 = 3;
/// How often to poll the shared scan while waiting for the light to appear.
const FIND_POLL: Duration = Duration::from_secs(2);
/// How often to re-report a light that has never been discovered (see [`LightActor::find`]).
const MISSING_REPORT: Duration = Duration::from_secs(60);
/// Backoff after a failed/ended session before reconnecting.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(4);
/// Gap between consecutive status-query writes, so a light's reply queue isn't
/// outrun (see [`send_status_queries`]).
const QUERY_SPACING: Duration = Duration::from_millis(60);
/// Gap between the sub-frames of a multi-frame (pixel) state, matching the app.
const PIXEL_FRAME_SPACING: Duration = Duration::from_millis(80);
/// The least time between any two frames written to one light.
///
/// A frame that arrives right behind another can be lost inside the fixture
/// (its radio module forwards frames to the LED controller over a serial link).
/// Measured 2026-11-12 on a TL120C, power-on followed by power-off and read
/// back with the state query: back to back the second frame was lost 4 times
/// in 10, 10 ms apart once in 10, 20 ms and more never (0 of 18). Until 1.10.3
/// the power-on and the state frame after it went out 0.3 ms apart, and from
/// 11-10 to 11-12 that dropped openHAB's "off" on every reconnect: the lights
/// kept their old colour, and the bridge, believing the state delivered, never
/// sent it again. The 15 Hz flush already spaces ordinary frames ~67 ms apart;
/// this also covers the pairs that were not: power command → state frame, and a
/// probe's status query → the next flush.
const MIN_WRITE_GAP: Duration = Duration::from_millis(50);
/// After a power-on, the state frames are sent once more this long later, in
/// case the first copy was lost all the same — sooner than the periodic
/// refresh, and also for effects, which the refresh leaves alone (see
/// [`Resends`]).
const REASSERT_AFTER: Duration = Duration::from_secs(1);
/// While parked on a stale platform record: how often to re-read the record.
const STALE_RECHECK: Duration = Duration::from_secs(60);
/// While parked: how often to repeat the warning that the light is not driven.
const STALE_REPORT: Duration = Duration::from_secs(600);

pub struct LightActor {
    cfg: LightCfg,
    /// This light's log label, resolved once by the bridge
    /// (`bridge::light_labels`) so the actor and its DMX sink provably log under
    /// the same name — including the MAC suffix two same-named lights get.
    label: String,
    adapter: Adapter,
    rx: watch::Receiver<LightState>,
    flush_hz: u32,
    probe_secs: u64,
    /// `[ble] refresh_secs`: resend an unchanged steady state this often (0 = never).
    refresh_secs: u64,
    scan: Arc<ScanCoordinator>,
    /// Fleet-wide stale-record recovery gate (see `recovery.rs`).
    recovery: Arc<StaleLinkRecovery>,
    /// The startup baseline and until when to hold it back (see
    /// [`holding_baseline`]); `None` when this run carried a real state over.
    hold_baseline: Option<(LightState, Instant)>,
    /// Every light's outage, shared and kept across restarts (see [`Outage`]).
    outages: Outages,
    /// When each light was last heard advertising (see [`Outage`]).
    heard: Arc<crate::controller::Heard>,
    /// The kernel's connection list, for the half-closed-link check (see
    /// [`LinkWatch`]).
    links: Arc<KernelLinks>,
}

impl LightActor {
    #[allow(clippy::too_many_arguments)] // one plumbing constructor, one call site
    pub fn new(
        cfg: LightCfg,
        label: String,
        adapter: Adapter,
        rx: watch::Receiver<LightState>,
        flush_hz: u32,
        probe_secs: u64,
        refresh_secs: u64,
        scan: Arc<ScanCoordinator>,
        recovery: Arc<StaleLinkRecovery>,
        hold_baseline: Option<(LightState, Instant)>,
        outages: Outages,
        heard: Arc<crate::controller::Heard>,
        links: Arc<KernelLinks>,
    ) -> Self {
        Self {
            cfg,
            label,
            adapter,
            rx,
            flush_hz,
            probe_secs,
            refresh_secs,
            scan,
            recovery,
            hold_baseline,
            outages,
            heard,
            links,
        }
    }

    /// This light's MAC (validated at config load).
    fn mac(&self) -> [u8; 6] {
        parse_mac(&self.cfg.mac).expect("validated mac")
    }

    /// Whether the platform's record of this light is still stale, for the
    /// recovery gate and the parked loop (see [`record_stale`]). Where the
    /// kernel's connection list is being read, it is asked too, with a reading
    /// taken after this check began: a light that reconnected by itself in the
    /// seconds after a power-cycle (BlueZ re-arms its auto-connect) is
    /// connected for real, and must not read as a record that survived the
    /// step, which would earn a needless bluetoothd restart.
    async fn still_stale(&self, p: &Peripheral) -> bool {
        if !ble::is_connected(p).await {
            return false;
        }
        record_stale(true, self.fresh_link(Instant::now()).await)
    }

    /// The kernel's view of this light's link from a reading taken at or
    /// after `asked` (see [`KernelLinks::fresh_list`]). `None` when there is
    /// no such reading: the list is not being read (off Linux, unreadable), or
    /// none came in time.
    async fn fresh_link(&self, asked: Instant) -> Option<LinkView> {
        let conns = self.links.fresh_list(asked).await?;
        Some(crate::controller::link_view(&conns, self.mac()))
    }

    /// Run `f` on this light's [`Outage`].
    fn with_outage<T>(&self, f: impl FnOnce(&mut Outage) -> T) -> T {
        let mut all = self.outages.lock().unwrap_or_else(|p| p.into_inner());
        f(all.entry(crate::config::normalize_mac(&self.cfg.mac)).or_default())
    }

    /// The light connected: close its outage, saying how long it lasted if it
    /// was long enough to matter.
    fn outage_over(&self, label: &str) {
        let Some(ended) = self.with_outage(Outage::connected) else { return };
        let lost = ended.since.map(|t| t.elapsed()).unwrap_or_default();
        if ended.resets > 0 || lost >= LOST_RESET_AFTER {
            info!(light = %label, lost_secs = lost.as_secs(), adapter_resets = ended.resets, "back after a long outage");
        }
    }

    /// The light is not connected. If it has been gone long enough, reset the
    /// adapter for it (see [`Outage`]). Linux only: the steps exist only there.
    async fn outage_check(&self, label: &str) {
        if !cfg!(target_os = "linux") {
            return;
        }
        let now = Instant::now();
        let last_heard = parse_mac(&self.cfg.mac).ok().and_then(|mac| self.heard.last(mac));
        let (due, spent, quiet, since, retrying) = self.with_outage(|o| {
            o.not_connected(now);
            o.heard(last_heard);
            let spent = o.spent(now);
            if spent {
                o.gave_up = true;
            }
            let quiet = o.quiet_due(now);
            if quiet {
                o.quiet_noted = true;
            }
            (o.reset_due(now), spent, quiet, o.since, o.not_before.is_some())
        });
        let lost_secs = since.map(|t| now.saturating_duration_since(t).as_secs()).unwrap_or_default();
        if quiet {
            warn!(
                light = %label, lost_secs,
                "this light is not connected and has not been heard advertising — it looks switched \
                 off, out of battery or out of range, so the bridge leaves the adapter alone and \
                 keeps looking for it"
            );
        }
        if spent {
            error!(
                light = %label, lost_secs, adapter_resets = LOST_MAX_RESETS,
                "this light is still unreachable after every reset the bridge will do for it — it \
                 keeps trying to reconnect, but check that it is powered on, in range, and not held \
                 by the phone app"
            );
        }
        let Some(n) = due else { return };
        let step = lost_reset_step(self.recovery.mode(), n);
        // Once per reset, not on every retry while the gate says "too soon".
        if !retrying {
            error!(
                light = %label, lost_secs, reset = n, of = LOST_MAX_RESETS, step = %step,
                "this light is advertising but has not been able to connect, and nothing else \
                 explains it — resetting the Bluetooth stack for it"
            );
        }
        let outcome = self.recovery.recover_step(Problem::LightUnreachable, label, step).await;
        let now = Instant::now();
        self.with_outage(|o| match outcome {
            StepOutcome::Ran(_) | StepOutcome::Failed(_) => {
                o.resets += 1;
                o.last = Some(now);
                o.not_before = None;
            }
            StepOutcome::RateLimited => o.not_before = Some(now + LOST_RETRY),
            StepOutcome::Disabled => {
                o.resets = LOST_MAX_RESETS;
                o.last = Some(now);
                o.gave_up = true;
            }
        });
        match outcome {
            StepOutcome::Ran(step) => info!(light = %label, step = %step, "reset done; the light keeps trying to reconnect"),
            StepOutcome::Failed(_) => {}
            StepOutcome::RateLimited => {
                debug!(light = %label, "a reset ran moments ago for something else; asking again shortly")
            }
            StepOutcome::Disabled => warn!(
                light = %label, mode = %self.recovery.mode(),
                "not resetting the Bluetooth stack for this light: stale_link_recovery does not allow \
                 it — reset it by hand (`btmgmt power off`, `btmgmt power on`) if it does not come back"
            ),
        }
    }

    fn label(&self) -> String {
        self.label.clone()
    }

    /// Run forever: (re)connect and serve until shut down.
    pub async fn run(mut self) {
        let label = self.label();
        // These were validated at config load; unwrap is safe.
        let mac_bytes = parse_mac(&self.cfg.mac).expect("validated mac");
        let profile = Profile::parse(&self.cfg.profile).expect("validated profile");
        let mut reconnect_count: u64 = 0;

        loop {
            // Not connected (yet, or again): a light that stays lost gets a
            // reset in time (see `Outage`).
            self.outage_check(&label).await;
            // Request the discovery scan for exactly as long as this light is
            // disconnected. The coordinator scans only while ≥1 such request is
            // outstanding (and even then in bursts), so a fully-connected fleet
            // does no scanning at all — which is what stops the cheap USB
            // controller choking on a permanent scan (see scan.rs).
            let mut searching = Some(self.scan.begin_search());
            let (peripheral, name, discovery_rssi) = self.find().await;
            // Discovery can race the platform's name cache (BlueZ may not have
            // local_name yet when we find the peripheral by MAC); an empty name
            // would make `driver = "auto"` mis-resolve an NH-* Home light to
            // Classic, so fall back to the configured name for resolution.
            let resolve_name: &str = if name.is_empty() {
                self.cfg.name.as_deref().unwrap_or("")
            } else {
                &name
            };
            let driver =
                Driver::resolve(&self.cfg.driver, profile, mac_bytes, resolve_name, self.cfg.cmd_type);
            info!(light = %label, ble_name = %name, driver = driver.label(), rssi = ?discovery_rssi, "connecting");

            let mut half_closed = false;
            match ble::connect_and_verify(&peripheral).await {
                Ok(chars) => {
                    info!(light = %label, "connected");
                    self.outage_over(&label);
                    // Connected: drop the discovery request for the whole session
                    // (re-acquired on the next loop iteration if the link drops).
                    searching = None;
                    // Power is driven entirely by the flushed LightState (the
                    // bridge seeds the initial state's power from
                    // `power_on_connect`), so there's no separate power-on here.
                    // Counted as connected for exactly the session's length
                    // (the service status line reads the count).
                    let live = self.scan.begin_session();
                    if let Err(e) =
                        self.session(&label, &peripheral, &chars, &driver, discovery_rssi).await
                    {
                        match e.downcast_ref::<HalfClosed>() {
                            Some(gone) => {
                                half_closed = true;
                                error!(
                                    light = %label, down_secs = gone.down_for.as_secs(),
                                    kernel_state = ?gone.state,
                                    "the kernel has dropped this light's link but the platform still \
                                     reports it connected — every command sent to it is going nowhere"
                                );
                            }
                            None => warn!(light = %label, error = %format!("{e:#}"), "session ended; will reconnect"),
                        }
                    }
                    drop(live);
                }
                Err(e) => warn!(light = %label, error = %format!("{e:#}"), "connect/verify failed"),
            }

            if half_closed {
                // The record is proven stale from below, so no disconnect: on
                // such a record the platform may never answer one. Nothing to
                // discover either while it insists the light is connected.
                drop(searching.take());
                self.stale_link(&label, &peripheral, Stale::KernelLinkGone).await;
            } else {
                // Release the link so the OS doesn't keep a half-open handle.
                // Bounded, and the one outcome that must never be retried is
                // handled here: a disconnect the platform never answers means
                // its record of this light is stale (recovery.rs has the whole
                // story).
                match ble::disconnect_outcome(&peripheral).await {
                    DisconnectOutcome::Done => {}
                    DisconnectOutcome::Failed(e) => {
                        debug!(light = %label, error = %format!("{e:#}"), "disconnect returned an error (ignored)")
                    }
                    DisconnectOutcome::Hung => {
                        // Nothing to discover while the platform insists the
                        // light is connected — scanning would not help, so
                        // release the request before parking.
                        drop(searching.take());
                        if self.confirm_stale(&label, &peripheral).await {
                            self.stale_link(&label, &peripheral, Stale::DisconnectHung).await;
                        }
                    }
                }
            }
            // Release the discovery request (if still held after a failed
            // connect) so we don't scan during the backoff sleep.
            drop(searching.take());
            // De-sync the herd: on a shared adapter, several actors reconnecting in
            // lockstep saturate it (scan + connect + disconnect) and starve each
            // other. Spread reconnects with per-light + per-attempt jitter on top of
            // the base backoff (deterministic, so no rng dependency).
            reconnect_count = reconnect_count.wrapping_add(1);
            let jitter_ms = (mac_bytes[5] as u64)
                .wrapping_mul(97)
                .wrapping_add(reconnect_count.wrapping_mul(211))
                % 3000;
            let backoff = RECONNECT_BACKOFF + Duration::from_millis(jitter_ms);
            info!(light = %label, backoff_secs = backoff.as_secs_f32(), "disconnected; reconnecting after backoff");
            tokio::time::sleep(backoff).await;
        }
    }

    /// A disconnect went unanswered. Is the platform's record of this light
    /// really stale, or is the platform merely unresponsive right now? Only
    /// the first is the recovery ladder's business — power-cycling the adapter
    /// (or restarting bluetoothd) because the daemon was busy for ten seconds
    /// would drop every healthy light for nothing, and a frozen daemon made
    /// exactly that happen on the rig (2026-09-02, bluetoothd SIGSTOPped: three
    /// healthy lights reported "stale" and one adapter cycle ran). So the record
    /// is called stale only when the platform POSITIVELY answers "connected" for
    /// the light and then leaves a second disconnect unanswered too. A platform
    /// that cannot answer the question at all is left to the stack watchdog
    /// (`bridge.rs`). The retry costs ten more seconds in the genuine case
    /// (and, before 1.11.2, one more of the shared session's reply slots).
    async fn confirm_stale(&self, label: &str, p: &Peripheral) -> bool {
        match ble::connected_state(p).await {
            Err(e) => {
                warn!(
                    light = %label, error = %format!("{e:#}"),
                    "disconnect went unanswered and the platform cannot say whether the light \
                     is connected — leaving it to the BLE stack watchdog"
                );
                false
            }
            Ok(false) => {
                debug!(light = %label, "disconnect went unanswered but the platform now reports the light disconnected");
                false
            }
            Ok(true) => match ble::disconnect_outcome(p).await {
                DisconnectOutcome::Hung => true,
                DisconnectOutcome::Done | DisconnectOutcome::Failed(_) => {
                    info!(
                        light = %label,
                        "a disconnect went unanswered once but the platform answered the retry — \
                         a transient stall, not a stale record"
                    );
                    false
                }
            },
        }
    }

    /// This light's record is stale — still "connected", no link behind it,
    /// connect a silent no-op: the platform never answered a disconnect for it,
    /// or the kernel has no working link to it (`cause`). Ask the fleet-wide
    /// gate to clear it (adapter power-cycle, then a bluetoothd restart, as
    /// `[ble] stale_link_recovery` allows), and if that does not do it, PARK:
    /// no connect, no disconnect, no listing — nothing that could hang — just a
    /// cheap check every [`STALE_RECHECK`] until the record clears (see
    /// [`LightActor::still_stale`]; or vanishes, e.g. bluetoothd restarted by
    /// hand), re-warning every [`STALE_REPORT`] so a light the bridge is not
    /// driving is never invisible in the log. Returns once the record has
    /// cleared; the caller's loop then re-discovers and reconnects.
    async fn stale_link(&self, label: &str, p: &Peripheral, cause: Stale) {
        match cause {
            Stale::DisconnectHung => warn!(
                light = %label, mode = %self.recovery.mode(),
                "the platform still reports this light connected but its link is gone and the \
                 disconnect request never completed (stale device record) — starting recovery"
            ),
            Stale::KernelLinkGone => warn!(
                light = %label, mode = %self.recovery.mode(),
                "the platform still reports this light connected but the kernel has no working \
                 link to it (stale device record) — starting recovery"
            ),
        }
        let still_stale = |_| self.still_stale(p);
        let mut outcome = self.recovery.recover(Problem::StaleRecord, label, still_stale).await;
        let parked_at = Instant::now();
        let mut next_report = STALE_REPORT;
        loop {
            match outcome {
                Outcome::AlreadyClear | Outcome::Cleared(_) => {
                    let how = match outcome {
                        Outcome::Cleared(step) => format!("cleared by the {step}"),
                        _ => "already clear".to_string(),
                    };
                    info!(light = %label, parked_secs = parked_at.elapsed().as_secs(), "stale device record {how}; reconnecting");
                    return;
                }
                Outcome::StillStale => error!(
                    light = %label,
                    "stale device record survived every permitted recovery step — parking this \
                     light until the record clears (restart bluetoothd or power-cycle the adapter)"
                ),
                Outcome::RateLimited => warn!(
                    light = %label,
                    "stale device record: recovery ran recently for another light — parking \
                     this light and retrying when a step is due again"
                ),
                Outcome::Disabled => warn!(
                    light = %label,
                    "stale device record: stale_link_recovery = \"off\" — parking this light; \
                     clear it by hand (restart bluetoothd or power-cycle the adapter)"
                ),
            }
            // A run that exhausted the ladder does not get to repeat it — that
            // would power-cycle the adapter every couple of minutes, dropping the
            // healthy lights each time, for a record it has already failed to
            // clear. Only a rate-limited run (the steps were skipped, not
            // failed) retries once they are due.
            let may_retry = matches!(outcome, Outcome::RateLimited);
            loop {
                tokio::time::sleep(STALE_RECHECK).await;
                if !self.still_stale(p).await {
                    info!(light = %label, parked_secs = parked_at.elapsed().as_secs(), "stale device record cleared; reconnecting");
                    return;
                }
                if may_retry {
                    outcome = self.recovery.recover(Problem::StaleRecord, label, still_stale).await;
                    if !matches!(outcome, Outcome::RateLimited) {
                        break; // re-enter the outer match to log the new outcome
                    }
                }
                if parked_at.elapsed() >= next_report {
                    next_report += STALE_REPORT;
                    error!(
                        light = %label, parked_secs = parked_at.elapsed().as_secs(),
                        "still parked on a stale device record — this light is not being driven; \
                         restart bluetoothd (`systemctl restart bluetooth`) or power-cycle the \
                         adapter to clear it"
                    );
                }
            }
        }
    }

    /// Poll the shared scan until our light appears. Returns the peripheral, its
    /// advertised name, and the discovery-time RSSI (the freshest signal reading
    /// this session will get — BlueZ clears the property once connected).
    ///
    /// A light that is never discovered at all (powered off, out of range, typo'd
    /// MAC) used to be completely silent at `info` — unlike a light that IS found
    /// but fails to connect, which warns on every attempt. So the wait is
    /// announced once, then re-reported at `warn` every [`MISSING_REPORT`] while
    /// it continues, on the same principle as the starved-channel warning: a
    /// light the bridge is not driving must never be invisible in the log.
    ///
    /// Errors from the listing itself are rate-limited to the same interval:
    /// this loop runs every [`FIND_POLL`] per disconnected light, so an adapter
    /// that has gone away must not turn into a permanent ~30-lines-a-minute
    /// warn stream (times the number of missing lights).
    async fn find(&self) -> (Peripheral, String, Option<i16>) {
        let label = self.label();
        let since = Instant::now();
        let mut announced = false;
        let mut next_report = MISSING_REPORT;
        // Independent rate limit for peripheral-listing errors — see the `Err`
        // arm below. Local to this call, so every fresh search starts by
        // reporting immediately.
        let mut last_err_report: Option<Instant> = None;
        let mut err_suppressed: u64 = 0;
        loop {
            match ble::find_scanned(&self.adapter, &self.cfg.mac).await {
                Ok(Some(found)) => {
                    if announced {
                        info!(
                            light = %label,
                            missing_secs = since.elapsed().as_secs(),
                            "found after waiting"
                        );
                    }
                    return found;
                }
                Ok(None) => {
                    // A light that stays lost may be one nothing can find.
                    self.outage_check(&label).await;
                    if !announced {
                        announced = true;
                        info!(
                            light = %label, mac = %self.cfg.mac,
                            "not discovered yet — waiting for it to advertise \
                             (is it powered on and in range?)"
                        );
                    } else if since.elapsed() >= next_report {
                        next_report += MISSING_REPORT;
                        warn!(
                            light = %label, mac = %self.cfg.mac,
                            missing_secs = since.elapsed().as_secs(),
                            "still not discovered — this light is not being driven"
                        );
                    } else {
                        debug!(light = %label, "not discovered yet; waiting");
                    }
                }
                // Rate-limited. This arm is reached every FIND_POLL (2 s) per
                // disconnected light, so a persistent adapter failure (dongle
                // unplugged, D-Bus gone, adapter powered off) would otherwise
                // emit ~30 warn lines a minute PER LIGHT for as long as it
                // lasts, churning the rotating file sink. Warn on the first
                // error, then at most once per MISSING_REPORT, carrying the
                // suppressed count so the true rate stays visible — a cap, not
                // a mute (the same rule the re-report above follows, and the
                // reason nothing here drops to silence).
                Err(e) => {
                    let now = Instant::now();
                    if report_due(last_err_report, now, MISSING_REPORT) {
                        warn!(
                            light = %label, error = %format!("{e:#}"), suppressed = err_suppressed,
                            "error listing peripherals"
                        );
                        last_err_report = Some(now);
                        err_suppressed = 0;
                    } else {
                        err_suppressed += 1;
                        debug!(light = %label, error = %e, "error listing peripherals");
                    }
                }
            }
            tokio::time::sleep(FIND_POLL).await;
        }
    }

    /// Active session: coalescing flush loop + liveness probing. Returns `Err`
    /// when the session should be torn down and reconnected.
    ///
    /// Note the select arms run their handlers to completion before the loop
    /// re-enters `select!` — so a probe against a *degrading* link can stall the
    /// flush arm for up to `PROBE_TIMEOUT` (12 s). That's a deliberate tradeoff:
    /// a link that slow isn't transferring write frames anyway (HW-proven on the
    /// TL60: 10 s of streamed colour over a −90 dBm "connected" link changed
    /// nothing), it's per-light (each actor is its own task, the fleet is never
    /// blocked), and on a healthy link the read returns in tens of ms.
    async fn session(
        &mut self,
        label: &str,
        p: &Peripheral,
        chars: &NeewerChars,
        driver: &Driver,
        discovery_rssi: Option<i16>,
    ) -> Result<()> {
        let flush_ms = (1000 / self.flush_hz.max(1)).max(1) as u64;
        let mut flush = interval(Duration::from_millis(flush_ms));
        flush.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut probe = interval(Duration::from_secs(self.probe_secs.max(1)));
        probe.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The first `interval` tick fires immediately; skip an instant probe so
        // we don't probe before the link has settled.
        probe.tick().await;

        // Connection-health probe target: a readable characteristic, if the platform
        // exposes one (Windows: usually Generic Access Device Name; BlueZ: none).
        let read_char = ble::find_readable_char(p);
        // Status reads are MAC-addressed, so only for MAC-carrying drivers
        // (classic/infinity, not Home).
        let query_mac = driver.mac();
        let probe_kind = match (&read_char, query_mac) {
            (Some(_), _) => "GATT read",
            (None, Some(_)) => "status write",
            (None, None) => "connection state only",
        };

        let mut last_sent: Option<LightState> = None;
        // Connection-health failures (consecutive probe misses); reset on success.
        let mut failures: u32 = 0;
        // Advertisement RSSI: BlueZ clears the live property once the device
        // connects, so the "most recent advertisement RSSI" for this session is
        // the value captured at discovery — fall back to it whenever the live
        // read is empty (which, with on-demand scanning, is nearly always).
        let rssi0 = ble::rssi(p).await.or(discovery_rssi);
        info!(
            light = %label,
            flush_hz = self.flush_hz,
            probe_secs = self.probe_secs,
            refresh_secs = self.refresh_secs,
            probe = probe_kind,
            rssi = ?rssi0,
            "session active"
        );

        // Status reads (protocol::queries/replies): subscribe to the notify char and
        // fire an initial battery/temp/version/state query. The replies are pure
        // telemetry, all best-effort — a light without notify is still fully
        // controllable.
        // Whether the operator has been WARNED that telemetry is off. Only a
        // failed subscribe warns (a stream merely ending mid-session is debug),
        // so this is what decides whether a later re-subscribe owes them a
        // matching `info` release line or is just noise — the same
        // warn-needs-a-release rule as `probe_edge` above.
        let mut notify_warned = false;
        let mut notif = match &chars.notify {
            Some(nc) => match ble::subscribe_notify(p, nc).await {
                Ok(stream) => Some(stream),
                Err(e) => {
                    notify_warned = true;
                    warn!(light = %label, error = %format!("{e:#}"), "notify subscribe failed; status reads disabled");
                    None
                }
            },
            None => None,
        };
        let mut status = StatusCache::default();
        // Every write of this session goes through one pacer (MIN_WRITE_GAP).
        let mut pacer = Pacer::default();
        // When to send the unchanged state again (see `Resends`).
        let mut resends = Resends::default();
        let refresh = (self.refresh_secs > 0).then(|| Duration::from_secs(self.refresh_secs));
        if let Some(mac) = query_mac {
            send_status_queries(&mut pacer, p, &chars.write, mac, true).await;
        }
        // The kernel's view of this link (see `LinkWatch`). Only readings taken
        // after the session began count: one from before says nothing about it.
        let session_start = Instant::now();
        let light_mac = self.mac();
        let mut link_watch = LinkWatch::default();
        let mut link_check = interval(LINK_CHECK);
        link_check.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = flush.tick() => {
                    let desired = *self.rx.borrow();
                    let now = Instant::now();
                    if holding_baseline(self.hold_baseline, &desired, now) {
                        // Waiting a few seconds for the console's state before
                        // sending the startup baseline (see `holding_baseline`).
                    } else if Some(desired) != last_sent {
                        // Power transitions first (pure decision — see
                        // `power_command` for the seed/failsafe corners).
                        match power_command(last_sent.map(|l| l.power), &desired) {
                            Some(true) => {
                                info!(light = %label, "power on");
                                pacer
                                    .write(p, &chars.write, &driver.power(true), MIN_WRITE_GAP)
                                    .await
                                    .map_err(|e| anyhow::anyhow!("power-on write failed: {e:#}"))?;
                                resends.powered_on(Instant::now());
                            }
                            Some(false) => {
                                info!(light = %label, "power off");
                                pacer
                                    .write(p, &chars.write, &driver.power(false), MIN_WRITE_GAP)
                                    .await
                                    .map_err(|e| anyhow::anyhow!("power-off write failed: {e:#}"))?;
                                resends.powered_off();
                            }
                            None => {}
                        }
                        if desired.power {
                            // The state command itself is per-frame at ArtNet rates,
                            // so it's debug (kept off the info console but in the file).
                            debug!(light = %label, state = %desired.summary(), "flush");
                            send_state(&mut pacer, p, &chars.write, driver, &desired).await?;
                        }
                        last_sent = Some(desired);
                        resends.sent(&desired, refresh, Instant::now());
                    } else if resends.due(now) {
                        trace!(light = %label, state = %desired.summary(), "re-sending the state");
                        // Fails the session like any other write: a write the
                        // platform refuses or never completes means the link is
                        // gone, and the console's next change would only find
                        // that out later.
                        resend(&mut pacer, p, &chars.write, driver, &desired).await?;
                        resends.resent(&desired, refresh, now);
                    }
                }
                _ = probe.tick() => {
                    // Advertisement RSSI (diagnostics only — not a liveness signal,
                    // but the most useful field for spotting a weak/flaky placement).
                    // Falls back to the discovery-time value: BlueZ clears the live
                    // property while connected, and the discovery reading IS the most
                    // recent advertisement RSSI this session has.
                    let rssi = ble::rssi(p).await.or(discovery_rssi);
                    if !ble::is_connected(p).await {
                        bail!("peripheral reports disconnected");
                    }

                    // If the notify stream dropped (a transient backend hiccup on a
                    // live link, or a prior disconnect), try to restore it — paced at
                    // the probe interval, so there's no tight re-subscribe loop. It's
                    // only telemetry; the connection health below is unaffected.
                    if notif.is_none() {
                        if let Some(nc) = &chars.notify {
                            if let Ok(stream) = ble::subscribe_notify(p, nc).await {
                                // `info` only if the loss was WARNED about, so the
                                // warning gets its release line; a stream that
                                // merely ended (debug) recovers at debug too.
                                if notify_warned {
                                    notify_warned = false;
                                    info!(light = %label, "notify stream re-subscribed; status reads back on");
                                } else {
                                    debug!(light = %label, "notify stream re-subscribed");
                                }
                                notif = Some(stream);
                            }
                        }
                    }

                    // Status telemetry (battery + temperature): the replies are logged,
                    // best-effort.
                    let queries_ok = match query_mac {
                        Some(mac) => send_status_queries(&mut pacer, p, &chars.write, mac, false).await,
                        None => true,
                    };

                    // CONNECTION HEALTH — where it exists, a cheap GATT read, answered
                    // by the radio, so it's stable and can't false-trip. With nothing
                    // to read (BlueZ), a refused write is the one signal left: without
                    // this, a device record whose link has gone would refuse every
                    // status query and stay "connected" until the next DMX change.
                    // Three consecutive misses = a genuinely dead link (weak signal /
                    // gone) → recycle.
                    let conn_ok = match &read_char {
                        Some(rc) => ble::probe_read(p, rc, PROBE_TIMEOUT).await,
                        None => queries_ok,
                    };
                    match probe_edge(conn_ok, failures, MAX_PROBE_FAILURES) {
                        ProbeEdge::Healthy => {}
                        // A blip that clears must SAY so at `info`: every failure
                        // below warns, so a recovery logged at `debug` left the
                        // default-level log showing a warning that never resolved.
                        ProbeEdge::Recovered { after } => {
                            info!(light = %label, after_failures = after, rssi = ?rssi,
                                  "connection probe recovered");
                            failures = 0;
                        }
                        ProbeEdge::Failed { failures: n } => {
                            failures = n;
                            warn!(light = %label, failures = n, probe = probe_kind, rssi = ?rssi,
                                  "connection probe failed");
                        }
                        // Still warns first, so the failure log stream is unchanged
                        // — only the recovery edge moved.
                        ProbeEdge::Dead { failures: n } => {
                            warn!(light = %label, failures = n, probe = probe_kind, rssi = ?rssi,
                                  "connection probe failed");
                            bail!("dead link: {n} consecutive failed probes ({probe_kind})");
                        }
                    }
                }
                // Does the kernel still have a working link to the light? A
                // write here is accepted whatever the answer, so nothing else
                // in the session can tell (2026-12-09).
                _ = link_check.tick() => {
                    let reading = self.links.latest(light_mac, Instant::now(), session_start);
                    if let LinkEdge::Gone { down_for, state } = link_watch.observe(reading, HALF_CLOSED_AFTER) {
                        // Only on the platform's positive word: one that cannot
                        // answer is the stack watchdog's business.
                        match ble::connected_state(p).await {
                            Ok(true) => return Err(HalfClosed { down_for, state }.into()),
                            Ok(false) => bail!("peripheral reports disconnected"),
                            Err(e) => debug!(
                                light = %label, error = %format!("{e:#}"),
                                "the kernel has no working link to this light and the platform cannot \
                                 say whether it is connected; checking again"
                            ),
                        }
                    }
                }
                // Status replies (battery/temp/version/state) pushed on the notify
                // characteristic. Decoded and logged; when the stream ends (disconnect)
                // we stop polling it. `pending()` parks this arm when there's no notify.
                notification = async {
                    match notif.as_mut() {
                        Some(stream) => stream.next().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match notification {
                        Some(n) => log_status(label, &n.value, &mut status),
                        None => {
                            // Stream closed (usually a disconnect, occasionally a backend
                            // hiccup on a live link). Mark it gone; the probe arm re-subscribes
                            // (paced) if the link is still up, and a real disconnect is caught
                            // by is_connected() on the next tick. No hair-trigger reconnect.
                            debug!(light = %label, "notify stream ended; will re-subscribe on next probe tick");
                            notif = None;
                        }
                    }
                }
            }
        }
    }
}

/// The power frame (if any) the flush loop should send for a state transition.
/// `prev_power` is the power of the last state flushed THIS session (`None` =
/// nothing flushed yet — every session starts over, because a reconnected light
/// may have been power-cycled and its true state is unknowable over this
/// write-only protocol).
///
/// - Power-ON on any transition into `power = true`, including the first flush.
/// - Power-OFF only for an ACTIVE off (DMX- or failsafe-demanded) not already
///   sent. The passive `seed` off — the pre-ArtNet baseline of a light with
///   `power_on_connect = false` — sends NOTHING: the user said hands-off, and
///   actively powering the light off at connect (as the code once did) is the
///   opposite of that. The poweroff failsafe still lands after a reconnect:
///   its states carry `seed = false` and `prev_power` starts as `None`, so the
///   off frame goes out.
fn power_command(prev_power: Option<bool>, desired: &LightState) -> Option<bool> {
    if desired.power {
        (prev_power != Some(true)).then_some(true)
    } else if desired.seed {
        None
    } else if prev_power != Some(false) {
        Some(false)
    } else {
        None
    }
}

/// Last-seen status values, so the actor logs battery/temp/firmware at `info` only
/// when they change (and at `debug` otherwise) instead of on every poll.
#[derive(Default)]
struct StatusCache {
    battery: Option<u8>,
    temp_c: Option<i16>,
    version: Option<(u8, u8, u8)>,
    external: bool,
}

/// Decode one notify frame and log it — known status at `info` on change (`debug`
/// unchanged), unrecognised frames at `debug` with the raw hex.
fn log_status(label: &str, data: &[u8], cache: &mut StatusCache) {
    let Some(reply) = replies::parse(data) else {
        debug!(light = %label, data = %ble::hexstr(data), "notify (undecoded)");
        return;
    };
    let changed = match reply {
        Reply::Battery { percent } => {
            let c = cache.battery != Some(percent);
            cache.battery = Some(percent);
            c
        }
        Reply::Temperature { celsius } => {
            let c = cache.temp_c != Some(celsius);
            cache.temp_c = Some(celsius);
            c
        }
        Reply::Version { major, minor, patch, .. } => {
            let v = (major, minor, patch);
            let c = cache.version != Some(v);
            cache.version = Some(v);
            c
        }
        Reply::ExternalPower { .. } => {
            let c = !cache.external;
            cache.external = true;
            c
        }
        Reply::Power { .. } | Reply::State { .. } => true,
    };
    if changed {
        info!(light = %label, status = %reply.summary(), "status");
    } else {
        debug!(light = %label, status = %reply.summary(), "status (unchanged)");
    }
}

/// Best-effort MAC-addressed status reads (battery/temp/firmware/state) — pure
/// telemetry. Replies land on the notify stream (see [`log_status`]). `full` adds
/// the version + state reads (used once per session); otherwise just battery +
/// temperature (polled each probe). Best-effort: a light that never replies (e.g.
/// the TL97C) is still fully controllable. Returns whether the platform accepted
/// every write, which is the connection probe where no GATT read is possible.
async fn send_status_queries(
    pacer: &mut Pacer,
    p: &Peripheral,
    write: &Characteristic,
    mac: [u8; 6],
    full: bool,
) -> bool {
    let mut frames = vec![queries::battery(mac), queries::temperature(mac)];
    if full {
        frames.push(queries::version(mac));
        frames.push(queries::state(mac));
    }
    // Spaced so the light's reply queue isn't outrun, and so the first query
    // does not land right behind the last flush frame (MIN_WRITE_GAP). The
    // pacer waits BEFORE a write, never after the last one: a trailing sleep
    // would just stall this select arm (and the flush arm with it), and the
    // next flush is paced against this write anyway.
    for f in &frames {
        if let Err(e) = pacer.write(p, write, f, QUERY_SPACING).await {
            debug!(error = %format!("{e:#}"), "status query write failed");
            return false;
        }
    }
    true
}

/// Write a state's frames. The first goes out at least [`MIN_WRITE_GAP`] after
/// the previous write. Most modes are one frame; Pixel emits several, spaced
/// [`PIXEL_FRAME_SPACING`] apart as the app does, so the effect registers (and,
/// for a static render, so PLAY establishes before PAUSE). Each frame is
/// MTU-chunked as needed (pixel palettes are over 20 bytes).
async fn send_state(
    pacer: &mut Pacer,
    p: &Peripheral,
    write: &Characteristic,
    driver: &Driver,
    desired: &LightState,
) -> Result<()> {
    for (i, frame) in driver.apply_frames(desired).iter().enumerate() {
        let gap = if i == 0 { MIN_WRITE_GAP } else { PIXEL_FRAME_SPACING };
        pacer
            .write(p, write, frame, gap)
            .await
            .map_err(|e| anyhow::anyhow!("flush write failed: {e:#}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(power: bool, seed: bool) -> LightState {
        LightState { power, seed, ..LightState::default() }
    }

    #[test]
    fn a_light_switched_off_since_the_start_is_never_reset() {
        // The TL60, off from the start: never heard, so no reset is ever due
        // for it, however long it stays away.
        let t0 = Instant::now();
        let mut o = Outage::default();
        for s in (0..200_000u64).step_by(2) {
            o.not_connected(t0 + Duration::from_secs(s));
            o.heard(None);
            assert_eq!(o.reset_due(t0 + Duration::from_secs(s)), None);
            assert!(!o.spent(t0 + Duration::from_secs(s)));
        }
    }

    #[test]
    fn a_light_that_cannot_get_in_after_a_restart_is_reset_too() {
        // After a reboot or an upgrade: never connected in this process, but
        // advertising and failing every connect. 1.11.0 left this one alone.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut o = Outage::default();
        o.not_connected(at(0));
        o.heard(Some(at(8)));
        assert_eq!(o.reset_due(at(8 + LOST_RESET_AFTER.as_secs() - 1)), None);
        assert_eq!(o.reset_due(at(8 + LOST_RESET_AFTER.as_secs())), Some(1));
        // And one that connects within seconds of the start ends its outage
        // there, quietly.
        let mut o = Outage::default();
        o.not_connected(at(0));
        let ended = o.connected().expect("the start counts as an outage");
        assert_eq!(ended.since, Some(at(0)));
        assert_eq!(o, Outage::default());
    }

    #[test]
    fn a_light_whose_battery_died_never_costs_the_others_a_reset() {
        // Connected, then gone and silent: switched off, battery flat, carried
        // away. Nothing the stack can fix, so no reset, ever; one line in the
        // log once it has been gone LOST_RESET_AFTER.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut o = Outage::default();
        o.connected();
        o.not_connected(at(0));
        // Heard only before it was lost: that is not hearing it now.
        o.heard(Some(at(0) - Duration::from_secs(1)));
        assert_eq!(o.heard_from, None);
        assert!(!o.quiet_due(at(LOST_RESET_AFTER.as_secs() - 1)));
        assert!(o.quiet_due(at(LOST_RESET_AFTER.as_secs())));
        o.quiet_noted = true;
        for s in (0..30 * 86_400u64).step_by(2) {
            o.heard(None);
            assert_eq!(o.reset_due(at(s)), None, "at {s} s");
            assert!(!o.quiet_due(at(s)), "said once");
            assert!(!o.spent(at(s)));
        }
    }

    #[test]
    fn a_light_heard_again_later_gets_its_resets_counted_from_then() {
        // New batteries an hour in, and it still cannot get back in.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut o = Outage::default();
        o.connected();
        o.not_connected(at(0));
        o.heard(Some(at(3_600)));
        o.heard(Some(at(3_700)));
        assert_eq!(o.heard_from, Some(at(3_600)), "the first time counts");
        assert_eq!(o.reset_due(at(3_600 + LOST_RESET_AFTER.as_secs() - 1)), None);
        assert_eq!(o.reset_due(at(3_600 + LOST_RESET_AFTER.as_secs())), Some(1));
        assert!(!o.quiet_due(at(3_700)), "heard, so not quiet");
    }

    #[test]
    fn a_lost_light_gets_two_resets_and_then_none() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut o = Outage::default();
        assert_eq!(o.connected(), None, "a first connect ends no outage");
        // Lost at 100 s and heard advertising straight away. Every check after
        // that keeps the outage's start.
        o.not_connected(at(100));
        o.heard(Some(at(100)));
        o.not_connected(at(500));
        assert_eq!(o.since, Some(at(100)));
        let first = 100 + LOST_RESET_AFTER.as_secs();
        assert_eq!(o.reset_due(at(first - 1)), None);
        assert_eq!(o.reset_due(at(first)), Some(1));
        o.resets = 1;
        o.last = Some(at(first));
        // The second waits LOST_RESET_AGAIN from the first, not from the loss.
        let second = first + LOST_RESET_AGAIN.as_secs();
        assert_eq!(o.reset_due(at(second - 1)), None);
        assert_eq!(o.reset_due(at(second)), Some(2));
        o.resets = 2;
        o.last = Some(at(second));
        // No third, ever.
        assert_eq!(o.reset_due(at(second * 100)), None);
        // The bridge says so once the last reset has had its time.
        assert!(!o.spent(at(second + 60)));
        assert!(o.spent(at(second + LOST_RESET_AGAIN.as_secs())));
        o.gave_up = true;
        assert!(!o.spent(at(second * 100)), "said once");
    }

    #[test]
    fn coming_back_ends_the_outage_and_restores_the_budget() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut o = Outage::default();
        o.connected();
        o.not_connected(at(0));
        o.heard(Some(at(5)));
        o.resets = 2;
        o.last = Some(at(9_000));
        o.gave_up = true;
        let ended = o.connected().expect("an outage was running");
        assert_eq!((ended.since, ended.resets), (Some(at(0)), 2));
        assert_eq!(o, Outage::default());
        // The next loss is a new outage with both resets available again, and
        // it has to be heard again: the last outage's hearing does not carry.
        o.not_connected(at(10_000));
        assert_eq!(o.reset_due(at(10_000) + LOST_RESET_AFTER), None);
        o.heard(Some(at(10_000)));
        assert_eq!(o.reset_due(at(10_000) + LOST_RESET_AFTER), Some(1));
    }

    #[test]
    fn a_reset_refused_as_too_soon_is_asked_for_again_later() {
        let t0 = Instant::now();
        let mut o = Outage::default();
        o.connected();
        o.not_connected(t0);
        o.heard(Some(t0));
        let due = t0 + LOST_RESET_AFTER;
        o.not_before = Some(due + LOST_RETRY);
        assert_eq!(o.reset_due(due), None);
        assert_eq!(o.reset_due(due + LOST_RETRY), Some(1));
    }

    fn down(at: Instant, state: Option<u16>) -> Option<LinkReading> {
        Some(LinkReading { at, view: LinkView::Down { state } })
    }

    fn up(at: Instant) -> Option<LinkReading> {
        Some(LinkReading { at, view: LinkView::Up })
    }

    #[test]
    fn the_2026_12_09_half_closed_link_is_reported_at_the_limit_and_not_before() {
        // The TL97C after the 05:02 stall: kernel state 8 from 05:03:06 on,
        // BlueZ still "connected", read every 5 s.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = LinkWatch::default();
        assert_eq!(w.observe(up(at(0)), HALF_CLOSED_AFTER), LinkEdge::Fine);
        for s in (5..35).step_by(5) {
            assert_eq!(w.observe(down(at(s), Some(BT_DISCONN)), HALF_CLOSED_AFTER), LinkEdge::Doubtful, "at {s} s");
        }
        assert_eq!(
            w.observe(down(at(35), Some(BT_DISCONN)), HALF_CLOSED_AFTER),
            LinkEdge::Gone { down_for: HALF_CLOSED_AFTER, state: Some(BT_DISCONN) }
        );
    }

    #[test]
    fn a_healthy_link_never_reads_as_half_closed_however_long_it_runs() {
        let t0 = Instant::now();
        let mut w = LinkWatch::default();
        for s in (0..500_000u64).step_by(5) {
            assert_eq!(w.observe(up(t0 + Duration::from_secs(s)), HALF_CLOSED_AFTER), LinkEdge::Fine);
        }
    }

    #[test]
    fn a_link_closing_normally_is_not_half_closed() {
        // A disconnect completes within the supervision timeout (4 s here, at
        // most 32 s by the standard), and a light dropping its link mid-session
        // is over before the next read; reconnects come back up.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = LinkWatch::default();
        for cycle in 0..1_000u64 {
            let base = cycle * 60;
            assert_eq!(w.observe(up(at(base)), HALF_CLOSED_AFTER), LinkEdge::Fine);
            for s in [5, 10, 15, 20, 25] {
                assert_eq!(w.observe(down(at(base + s), Some(BT_DISCONN)), HALF_CLOSED_AFTER), LinkEdge::Doubtful);
            }
        }
    }

    #[test]
    fn the_same_reading_seen_twice_counts_once() {
        // The session checks every 5 s and the list is read every 5 s, so a
        // check can find the reading it saw last time. Only the readings'
        // own times count, never the checks'.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = LinkWatch::default();
        let one = down(at(0), None);
        for _ in 0..1_000 {
            assert_eq!(w.observe(one, HALF_CLOSED_AFTER), LinkEdge::Doubtful);
        }
        // An older reading arriving late changes nothing either.
        assert_eq!(w.observe(up(at(0)), HALF_CLOSED_AFTER), LinkEdge::Doubtful);
        assert_eq!(w.observe(down(at(29), None), HALF_CLOSED_AFTER), LinkEdge::Doubtful);
        assert_eq!(w.observe(down(at(30), None), HALF_CLOSED_AFTER), LinkEdge::Gone { down_for: HALF_CLOSED_AFTER, state: None });
    }

    #[test]
    fn a_missing_reading_neither_starts_nor_ends_a_run() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Nothing to read at all (Windows, or the list cannot be read): fine.
        let mut w = LinkWatch::default();
        for _ in 0..1_000 {
            assert_eq!(w.observe(None, HALF_CLOSED_AFTER), LinkEdge::Fine);
        }
        // Down, then readings missing for a while, then down again: the run
        // kept going through the gap.
        assert_eq!(w.observe(down(at(0), Some(8)), HALF_CLOSED_AFTER), LinkEdge::Doubtful);
        assert_eq!(w.observe(None, HALF_CLOSED_AFTER), LinkEdge::Doubtful);
        assert!(matches!(w.observe(down(at(40), Some(8)), HALF_CLOSED_AFTER), LinkEdge::Gone { .. }));
        // Up ends it; the next run starts from its own first reading.
        let mut w = LinkWatch::default();
        assert_eq!(w.observe(down(at(0), Some(8)), HALF_CLOSED_AFTER), LinkEdge::Doubtful);
        assert_eq!(w.observe(up(at(20)), HALF_CLOSED_AFTER), LinkEdge::Fine);
        assert_eq!(w.observe(down(at(25), Some(8)), HALF_CLOSED_AFTER), LinkEdge::Doubtful);
        assert_eq!(w.observe(down(at(54), Some(8)), HALF_CLOSED_AFTER), LinkEdge::Doubtful);
        assert!(matches!(w.observe(down(at(55), Some(8)), HALF_CLOSED_AFTER), LinkEdge::Gone { .. }));
    }

    #[test]
    fn the_half_closed_limit_outlasts_any_legal_disconnect() {
        // The longest supervision timeout the standard allows is 32 s; one
        // reading period on top keeps a link that closes at the limit safe.
        const { assert!(HALF_CLOSED_AFTER.as_secs() >= 30) };
        const { assert!(LINK_CHECK.as_secs() * 2 <= HALF_CLOSED_AFTER.as_secs()) };
        assert!(HALF_CLOSED_AFTER < crate::controller::STALL_AFTER);
    }

    #[test]
    fn a_record_is_stale_only_without_a_working_kernel_link() {
        let down = |state| Some(LinkView::Down { state });
        // The platform says disconnected: cleared, whatever the kernel says.
        assert!(!record_stale(false, None));
        assert!(!record_stale(false, down(Some(BT_DISCONN))));
        assert!(!record_stale(false, Some(LinkView::Up)));
        // Connected per the platform, and the kernel has no working link.
        assert!(record_stale(true, down(Some(BT_DISCONN))));
        assert!(record_stale(true, down(None)));
        assert!(record_stale(true, down(Some(5))));
        // Connected per the platform AND in the kernel: the light reconnected
        // by itself after the power-cycle. Not stale, so no bluetoothd restart.
        assert!(!record_stale(true, Some(LinkView::Up)));
        // No kernel reading to go by: the platform's word stands, as before.
        assert!(record_stale(true, None));
        // The wait outlasts one read period, so a fresh reading can arrive.
        assert!(crate::controller::FRESH_READING_WAIT > crate::controller::CHECK_EVERY);
        assert!(crate::controller::FRESH_READING_WAIT < crate::controller::LINKS_MAX_AGE);
    }

    #[test]
    fn a_half_closed_link_says_what_the_kernel_holds() {
        let stuck = HalfClosed { down_for: Duration::from_secs(35), state: Some(BT_DISCONN) };
        assert_eq!(
            stuck.to_string(),
            "the kernel has its connection stuck closing and has carried nothing to it for 35 s, \
             while the platform still reports it connected"
        );
        let reaped = HalfClosed { down_for: Duration::from_secs(30), state: None };
        assert!(reaped.to_string().starts_with("the kernel holds no connection to it at all"));
        let other = HalfClosed { down_for: Duration::from_secs(30), state: Some(5) };
        assert!(other.to_string().starts_with("the kernel has its connection in state 5"));
        // Survives the anyhow round trip the session's error takes.
        let e: anyhow::Error = stuck.into();
        assert_eq!(e.downcast_ref::<HalfClosed>(), Some(&stuck));
    }

    #[test]
    fn the_second_reset_restarts_the_daemon_only_where_the_mode_allows() {
        assert_eq!(lost_reset_step(RecoveryMode::Auto, 1), Step::CycleAdapter);
        assert_eq!(lost_reset_step(RecoveryMode::Auto, 2), Step::RestartDaemon);
        assert_eq!(lost_reset_step(RecoveryMode::Adapter, 1), Step::CycleAdapter);
        assert_eq!(lost_reset_step(RecoveryMode::Adapter, 2), Step::CycleAdapter);
        // The TL21C's ordinary outages (31 and 34 min at worst) cost at most
        // one reset; the multi-day ones get both within a few hours.
        assert!(LOST_RESET_AFTER < Duration::from_secs(31 * 60));
        assert!(LOST_RESET_AFTER + LOST_RESET_AGAIN < Duration::from_secs(3 * 3600));
    }

    #[test]
    fn writes_are_spaced_by_the_gap() {
        let t0 = Instant::now();
        let gap = MIN_WRITE_GAP;
        // First write of a session: no wait.
        assert_eq!(pace_delay(None, t0, gap), Duration::ZERO);
        // Right behind the previous write (the 0.3 ms power-on → state pair):
        // wait out the whole gap.
        assert_eq!(pace_delay(Some(t0), t0, gap), gap);
        // Part-way through: wait the rest.
        assert_eq!(pace_delay(Some(t0), t0 + Duration::from_millis(30), gap), Duration::from_millis(20));
        // The gap has passed (a 15 Hz flush tick is ~67 ms): no wait.
        assert_eq!(pace_delay(Some(t0), t0 + Duration::from_millis(67), gap), Duration::ZERO);
        // A clock that looks to run backwards waits the gap, never panics.
        assert_eq!(pace_delay(Some(t0 + Duration::from_secs(1)), t0, gap), Duration::from_secs(1) + gap);
        // Measured: 20 ms was always enough, so the gap must not be less.
        const { assert!(MIN_WRITE_GAP.as_millis() >= 20) };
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
    fn the_startup_baseline_waits_for_the_console_but_not_for_ever() {
        let t0 = Instant::now();
        let baseline = state(true, false);
        let until = t0 + Duration::from_secs(4);
        let hold = Some((baseline, until));
        // Nothing from the console yet: hold the baseline back.
        assert!(holding_baseline(hold, &baseline, t0));
        // The console's state arrived (openHAB's 0,0,0 → HSI at 0 %): send it.
        let dark = LightState { mode: crate::protocol::Mode::Hsi, brightness: 0, ..baseline };
        assert!(!holding_baseline(hold, &dark, t0));
        // No console at all: the baseline goes out once the grace has passed.
        assert!(!holding_baseline(hold, &baseline, until));
        // A restart that carried a state over holds nothing.
        assert!(!holding_baseline(None, &baseline, t0));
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
        // light's power — the old code actively sent power-OFF here, switching
        // off a light the user had turned on manually.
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
    fn rate_limited_repeats_are_due_only_after_the_interval() {
        // Guards the peripheral-listing error throttle in `find`: that arm runs
        // every FIND_POLL (2 s) per disconnected light, so a dead adapter used to
        // warn ~30 times a minute per light for as long as it stayed dead.
        use std::time::Instant;
        let t0 = Instant::now();
        assert!(report_due(None, t0, MISSING_REPORT), "the first report is always due");
        assert!(!report_due(Some(t0), t0 + Duration::from_secs(2), MISSING_REPORT));
        assert!(!report_due(Some(t0), t0 + Duration::from_secs(59), MISSING_REPORT));
        assert!(
            report_due(Some(t0), t0 + MISSING_REPORT, MISSING_REPORT),
            "the interval boundary is inclusive — a repeat must not need 60 s + ε"
        );
        assert!(report_due(Some(t0), t0 + Duration::from_secs(3600), MISSING_REPORT));
        // A `now` that appears to precede the last report saturates to zero
        // rather than panicking, and simply isn't due.
        assert!(!report_due(Some(t0 + Duration::from_secs(10)), t0, MISSING_REPORT));
    }

    #[test]
    fn probe_edge_announces_recovery_as_well_as_failure() {
        use ProbeEdge::*;
        // Healthy link, nothing outstanding — silent.
        assert_eq!(probe_edge(true, 0, MAX_PROBE_FAILURES), Healthy);
        // A blip that clears: this is the edge that used to log at `debug`, so a
        // WARN was left standing with no resolution at the default level.
        assert_eq!(probe_edge(true, 1, MAX_PROBE_FAILURES), Recovered { after: 1 });
        assert_eq!(probe_edge(true, 2, MAX_PROBE_FAILURES), Recovered { after: 2 });
        // Failures accumulate; the count reported is AFTER this probe.
        assert_eq!(probe_edge(false, 0, MAX_PROBE_FAILURES), Failed { failures: 1 });
        assert_eq!(probe_edge(false, 1, MAX_PROBE_FAILURES), Failed { failures: 2 });
        // Reaching the limit is fatal to the session (inclusive, as before).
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
        // map_dmx output must always be an active state — if this ever regressed,
        // a DMX-driven light could be mistaken for a hands-off seed.
        let st = crate::profile::map_dmx(
            Profile::Rgb,
            &[255, 0, 0],
            crate::profile::CctRange::default(),
        );
        assert!(!st.seed);
        assert!(st.power);
    }
}
