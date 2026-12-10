//! Recovery from a STALE platform device record — a light the OS Bluetooth
//! stack reports as connected although its link is gone.
//!
//! Found on the test rig on 2026-09-02 after the whole fleet had been dark for
//! four days. What happens, measured on BlueZ 5.82 + Linux 6.12 (see the
//! project notes for the full trace):
//!
//! - A marginal fixture's LE link drops in a way that leaves bluetoothd's
//!   device record saying `Connected: yes` while the kernel holds no connection
//!   for it (a bluetoothd state desync; the flapping −90 dBm TL21C produced it).
//! - From then on `Device1.Connect()` on that record is a **silent no-op**
//!   ("Connection successful" in 38 ms, no link created), so the actor's
//!   connect succeeds instantly and its first write fails.
//! - `Device1.Disconnect()` **never returns**: bluetoothd asks the kernel to
//!   disconnect, kernels ≥ 6.11 answer `-ENOTCONN`, which the management API
//!   reports as status `0x0e` "Disconnected", and bluetoothd 5.82 treats that
//!   as a hard failure (`Failed to disconnect device: Disconnected (0x0e)`) and
//!   skips the cleanup that would have replied. Older kernels reported
//!   "Not Connected" (0x02) here, which bluetoothd handles as "already
//!   disconnected" — so the record used to heal itself on the first attempt.
//!   bluez fixed its side on 2025-07-15 (commit 8c9977b021, "adapter: Fix
//!   RemoveDevice timeout when device already disconnected", bluez/bluez#1421):
//!   5.84 and later treat 0x0e like 0x02. Debian 13 ships 5.82 without that
//!   patch, which is why this module exists.
//! - `Adapter1.RemoveDevice()` on such a record hangs the same way (it routes
//!   a "connected" device through the same disconnect path).
//! - Every un-answered D-Bus method call occupies one of the **128 pending
//!   replies** dbus-daemon allows per connection, and the system bus ships with
//!   `reply_timeout = -1` ("never"), so those slots are never returned. After
//!   128 hung disconnects (one per reconnect cycle, ~35 s apart — 75 minutes)
//!   the bus refused EVERY call from the bridge's connection, including the
//!   peripheral listing every other light depends on, and the whole fleet went
//!   dark while the process stayed up.
//!
//! The actor now detects the hang ([`crate::ble::disconnect_outcome`]) after
//! [`crate::ble::DISCONNECT_TIMEOUT`] instead of the library's 30 s, never
//! issues a second disconnect to a record it knows to be stale, and asks this
//! module to clear the record. (Since 1.11.2 the disconnect goes out on a D-Bus
//! connection of its own, so an unanswered one costs the shared session no
//! slot at all.) The actor also asks when the kernel proves a record stale: no
//! working link to a light the platform calls connected (see `light.rs`).
//! Nothing that goes through the device object can clear it, so the ladder
//! works on the adapter and the daemon instead:
//!
//! 1. **Power-cycle the adapter** (`Adapter1.Powered` off → on). bluetoothd
//!    walks its connection list on power-off and marks those devices
//!    disconnected. Drops every live link for a few seconds; the actors
//!    reconnect.
//! 2. **Restart bluetoothd** (`systemctl restart bluetooth`, asked over D-Bus).
//!    Rebuilds the daemon's state from scratch; the bridge already survives
//!    this (hardware-tested 2026-08-25: every light back within 16 s).
//!
//! Each step is fleet-wide, so a shared gate serialises episodes and
//! rate-limits the steps ([`ADAPTER_CYCLE_MIN_GAP`], [`DAEMON_RESTART_MIN_GAP`]).
//! `[ble] stale_link_recovery` selects how far the ladder may go; with it off,
//! the actor only parks the light (no leak, loud log) until the record clears
//! by other means. Both platform steps exist only on Linux/BlueZ — the only
//! backend with this failure — and report `Unsupported` elsewhere.
//!
//! The same ladder, through the same gate, serves one other problem
//! ([`Problem::ScanBlocked`]): the discovery scan cannot be started at all for
//! minutes while a light is waiting to be found — a wedged controller, or an
//! adapter that refuses to power on. (One merely powered OFF is not this case:
//! a scan start powers the adapter on first.) An adapter power-cycle resets
//! the controller. See `scan.rs`.
//!
//! And [`Problem::ControllerStalled`]: the controller has stopped passing LE
//! traffic while every light still reads as connected;
//! [`Problem::ControllerDeaf`]: it has stopped hearing advertisements, so with
//! every link gone no light can ever reconnect; and [`Problem::DiscoveryStuck`]:
//! the kernel's discovery has stuck and no command reaches the controller, so
//! no missing light can come back. See `controller.rs`.
//!
//! [`Problem::KernelStuck`]: the kernel holds a configured light's connection
//! stuck closing (Linux 6.1 never gives up on a disconnect the controller
//! never completed), so every reconnect to that light hangs. See
//! `controller.rs`.
//!
//! Last, [`Problem::LightUnreachable`]: one light that was connected has not
//! come back for a long time, for no reason any check above can name. That
//! one gets single steps with no verdict ([`StaleLinkRecovery::recover_step`]):
//! the light's own reconnect loop is the judge. See `light.rs`.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// How far the recovery ladder may go — `[ble] stale_link_recovery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryMode {
    /// Power-cycle the adapter; if the record is still stale, restart bluetoothd.
    Auto,
    /// Power-cycle the adapter only.
    Adapter,
    /// Detect and park only — never touch the adapter or the daemon.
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
}

impl std::fmt::Display for RecoveryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a recovery request is for. The ladder and its rate limits are the
/// same; only the log lines differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// A light's platform device record is stale (`light.rs`).
    StaleRecord,
    /// Discovery scans cannot be started at all (`scan.rs`).
    ScanBlocked,
    /// The controller has stopped passing traffic (`controller.rs`).
    ControllerStalled,
    /// The controller has stopped hearing advertisements while no light is
    /// connected, so none can reconnect (`controller.rs`).
    ControllerDeaf,
    /// Discovery scans are accepted but no command reaches the controller
    /// (`controller.rs`).
    DiscoveryStuck,
    /// A light that was connected has not come back for a long time
    /// (`light.rs`).
    LightUnreachable,
    /// The kernel holds a light's connection stuck closing, so no reconnect to
    /// it can complete (`controller.rs`).
    KernelStuck,
}

impl Problem {
    /// How long a step gets to show results before the next one runs. A stale
    /// record or a blocked scan can be re-checked right away. A stalled
    /// controller cannot: the only proof it is working again is data from a
    /// light, and the lights first have to notice the drop (up to one probe
    /// interval), sit out their backoff and be found by a scan burst. A
    /// power-cycle has been measured taking 49 s from start to every light
    /// back (2026-09-12).
    fn settle_limit(self) -> Duration {
        match self {
            Problem::StaleRecord | Problem::ScanBlocked | Problem::LightUnreachable | Problem::KernelStuck => SETTLE,
            Problem::ControllerStalled | Problem::ControllerDeaf | Problem::DiscoveryStuck => {
                STALL_SETTLE_LIMIT
            }
        }
    }
}

/// When a recovery request asks whether its problem is still there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Before any step has run.
    Before,
    /// After `step` ran; `first` marks the first look after it, which a judge
    /// that needs a baseline taken after the step can use.
    After { step: Step, first: bool },
}

/// What [`StaleLinkRecovery::recover_step`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// The step ran; whether it helped is the caller's to judge.
    Ran(Step),
    /// The step was attempted and failed.
    Failed(Step),
    /// The step ran too recently.
    RateLimited,
    /// `stale_link_recovery = "off"`, or the step is beyond what the mode allows.
    Disabled,
}

/// One rung of the ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    CycleAdapter,
    RestartDaemon,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Step::CycleAdapter => "adapter power-cycle",
            Step::RestartDaemon => "bluetoothd restart",
        })
    }
}

/// Minimum spacing between adapter power-cycles, fleet-wide. A cycle drops
/// every live link, so two stale records found seconds apart must share one.
pub const ADAPTER_CYCLE_MIN_GAP: Duration = Duration::from_secs(120);
/// Minimum spacing between daemon restarts, fleet-wide.
pub const DAEMON_RESTART_MIN_GAP: Duration = Duration::from_secs(600);
/// How long a step is given to take effect before the record is re-checked.
const SETTLE: Duration = Duration::from_secs(4);
/// See [`Problem::settle_limit`].
const STALL_SETTLE_LIMIT: Duration = Duration::from_secs(90);

/// When each step last ran (fleet-wide).
#[derive(Debug, Default, Clone, Copy)]
pub struct History {
    pub last_adapter_cycle: Option<Instant>,
    pub last_daemon_restart: Option<Instant>,
}

/// Whether a rate-limited step is due: never run, or `gap` has elapsed.
/// Saturating, so a clock that appears to run backwards is just "not due".
fn due(last: Option<Instant>, now: Instant, gap: Duration) -> bool {
    last.is_none_or(|t| now.duration_since(t) >= gap)
}

/// The steps one stale-link episode may take, in order, given the configured
/// mode and how recently each step ran. Pure, so the ladder is testable without
/// an adapter: `Off` yields nothing, `Adapter` at most the power-cycle, `Auto`
/// the power-cycle then the daemon restart — each only if its gap has passed.
pub fn plan(mode: RecoveryMode, history: History, now: Instant) -> Vec<Step> {
    let mut steps = Vec::new();
    if mode == RecoveryMode::Off {
        return steps;
    }
    if due(history.last_adapter_cycle, now, ADAPTER_CYCLE_MIN_GAP) {
        steps.push(Step::CycleAdapter);
    }
    if mode == RecoveryMode::Auto && due(history.last_daemon_restart, now, DAEMON_RESTART_MIN_GAP) {
        steps.push(Step::RestartDaemon);
    }
    steps
}

/// What one recovery request achieved.
#[derive(Debug)]
pub enum Outcome {
    /// The record had already cleared (typically by another light's episode)
    /// before any step ran.
    AlreadyClear,
    /// A step cleared it.
    Cleared(Step),
    /// Every permitted step ran and the record is still stale.
    StillStale,
    /// Nothing was due: every permitted step ran too recently.
    RateLimited,
    /// `stale_link_recovery = "off"`.
    Disabled,
}

/// When each step last ran, shared by every gate the process builds — see
/// [`StaleLinkRecovery::with_history`].
pub type SharedHistory = Arc<Mutex<History>>;

/// The fleet-wide recovery gate. One per bridge run; every light actor (and the
/// scan coordinator) holds a clone of the `Arc`.
pub struct StaleLinkRecovery {
    mode: RecoveryMode,
    /// The adapter's platform id (`hci0`), for the power-cycle step.
    adapter_id: String,
    state: SharedHistory,
}

impl StaleLinkRecovery {
    pub fn new(mode: RecoveryMode, adapter_id: String) -> Self {
        Self::with_history(mode, adapter_id, SharedHistory::default())
    }

    /// A gate whose rate limits are kept in `history`. The bridge passes the
    /// same history to the gate of every run, so an in-process restart does
    /// not reset them: otherwise a fault that also made the bridge restart
    /// (the adapter vanishing during a bluetoothd restart, say) could earn a
    /// fresh power-cycle every couple of minutes, for ever.
    pub fn with_history(mode: RecoveryMode, adapter_id: String, history: SharedHistory) -> Self {
        Self { mode, adapter_id, state: history }
    }

    pub fn mode(&self) -> RecoveryMode {
        self.mode
    }

    /// Try to clear `problem` for `subject` (a light's label, for a stale
    /// record). `still_bad` re-reads the platform's view (true = the problem is
    /// still there: the light still reported connected, or a scan still cannot
    /// start); it is consulted before anything runs and after every step, so no
    /// step runs for a problem that has already cleared. It is told which of
    /// those it is ([`Check`]).
    ///
    /// Episodes are serialised: a second request arriving while a step is in
    /// flight waits, then re-checks — the first one's power-cycle usually
    /// cleared it too.
    pub async fn recover<F, Fut>(&self, problem: Problem, subject: &str, still_bad: F) -> Outcome
    where
        F: Fn(Check) -> Fut,
        Fut: Future<Output = bool>,
    {
        let mut history = self.state.lock().await;
        if !still_bad(Check::Before).await {
            return Outcome::AlreadyClear;
        }
        if self.mode == RecoveryMode::Off {
            return Outcome::Disabled;
        }
        let steps = plan(self.mode, *history, Instant::now());
        if steps.is_empty() {
            return Outcome::RateLimited;
        }
        for step in steps {
            let now = Instant::now();
            match step {
                Step::CycleAdapter => history.last_adapter_cycle = Some(now),
                Step::RestartDaemon => history.last_daemon_restart = Some(now),
            }
            self.announce(problem, subject, step);
            let attempted = match step {
                Step::CycleAdapter => platform::power_cycle_adapter(&self.adapter_id).await,
                Step::RestartDaemon => platform::restart_bluetoothd().await,
            };
            if let Err(e) = attempted {
                self.step_failed(problem, subject, step, &e);
                continue;
            }
            let give_up_at = Instant::now() + problem.settle_limit();
            let mut first = true;
            loop {
                tokio::time::sleep(SETTLE).await;
                if !still_bad(Check::After { step, first }).await {
                    return Outcome::Cleared(step);
                }
                first = false;
                if Instant::now() >= give_up_at {
                    break;
                }
            }
            match problem {
                Problem::StaleRecord => warn!(light = %subject, step = %step, "stale device record survived this step"),
                Problem::ScanBlocked => warn!(step = %step, "discovery scans still cannot start after this step"),
                Problem::ControllerStalled => warn!(step = %step, "no data has come back from any light after this step"),
                Problem::ControllerDeaf => {
                    warn!(step = %step, "the controller still hears no advertisement and no light has connected after this step")
                }
                Problem::DiscoveryStuck => {
                    warn!(step = %step, "Bluetooth discovery still reaches no controller and no missing light has come back after this step")
                }
                Problem::LightUnreachable => warn!(light = %subject, step = %step, "the light is still unreachable after this step"),
                Problem::KernelStuck => {
                    warn!(step = %step, "the kernel still holds a light's connection stuck closing after this step")
                }
            }
        }
        Outcome::StillStale
    }

    /// Run exactly `step` for `problem`, without judging the result: the
    /// caller watches for it to work. For a light that has been unreachable a
    /// long time the light's own reconnect loop is the only judge, and it
    /// cannot reconnect while this waits. `off` and a step beyond the mode
    /// (a daemon restart in `adapter`) are [`StepOutcome::Disabled`]; a step
    /// that ran too recently, for this problem or any other, is
    /// [`StepOutcome::RateLimited`].
    pub async fn recover_step(&self, problem: Problem, subject: &str, step: Step) -> StepOutcome {
        let mut history = self.state.lock().await;
        if matches!((self.mode, step), (RecoveryMode::Off, _) | (RecoveryMode::Adapter, Step::RestartDaemon)) {
            return StepOutcome::Disabled;
        }
        let now = Instant::now();
        let (last, gap) = match step {
            Step::CycleAdapter => (&mut history.last_adapter_cycle, ADAPTER_CYCLE_MIN_GAP),
            Step::RestartDaemon => (&mut history.last_daemon_restart, DAEMON_RESTART_MIN_GAP),
        };
        if !due(*last, now, gap) {
            return StepOutcome::RateLimited;
        }
        *last = Some(now);
        self.announce(problem, subject, step);
        let attempted = match step {
            Step::CycleAdapter => platform::power_cycle_adapter(&self.adapter_id).await,
            Step::RestartDaemon => platform::restart_bluetoothd().await,
        };
        match attempted {
            Ok(()) => StepOutcome::Ran(step),
            Err(e) => {
                self.step_failed(problem, subject, step, &e);
                StepOutcome::Failed(step)
            }
        }
    }

    /// The line that says a step could not be carried out.
    fn step_failed(&self, problem: Problem, subject: &str, step: Step, e: &anyhow::Error) {
        let error = format!("{e:#}");
        match problem {
            Problem::StaleRecord => {
                warn!(light = %subject, step = %step, error = %error, "stale link recovery step failed")
            }
            Problem::ScanBlocked => warn!(step = %step, error = %error, "discovery scan recovery step failed"),
            Problem::ControllerStalled => {
                warn!(step = %step, error = %error, "controller stall recovery step failed")
            }
            Problem::ControllerDeaf => warn!(step = %step, error = %error, "deaf controller recovery step failed"),
            Problem::DiscoveryStuck => {
                warn!(step = %step, error = %error, "stuck discovery recovery step failed")
            }
            Problem::LightUnreachable => {
                warn!(light = %subject, step = %step, error = %error, "unreachable light recovery step failed")
            }
            Problem::KernelStuck => warn!(step = %step, error = %error, "stuck connection recovery step failed"),
        }
    }

    /// The line that says a step is about to run.
    fn announce(&self, problem: Problem, subject: &str, step: Step) {
        match (problem, step) {
            (Problem::StaleRecord, Step::CycleAdapter) => info!(
                light = %subject, adapter = %self.adapter_id,
                "stale link recovery: power-cycling the Bluetooth adapter \
                 (every light will drop and reconnect)"
            ),
            (Problem::StaleRecord, Step::RestartDaemon) => warn!(
                light = %subject,
                "stale link recovery: restarting bluetoothd (systemd bluetooth.service) \
                 — the adapter power-cycle did not clear the record"
            ),
            (Problem::ScanBlocked, Step::CycleAdapter) => warn!(
                adapter = %self.adapter_id,
                "discovery scan recovery: power-cycling the Bluetooth adapter \
                 (every light will drop and reconnect)"
            ),
            (Problem::ScanBlocked, Step::RestartDaemon) => warn!(
                "discovery scan recovery: restarting bluetoothd (systemd bluetooth.service) \
                 — discovery is still blocked"
            ),
            (Problem::ControllerStalled, Step::CycleAdapter) => warn!(
                adapter = %self.adapter_id,
                "controller stall recovery: power-cycling the Bluetooth adapter"
            ),
            (Problem::ControllerStalled, Step::RestartDaemon) => warn!(
                "controller stall recovery: restarting bluetoothd (systemd bluetooth.service)"
            ),
            (Problem::ControllerDeaf, Step::CycleAdapter) => warn!(
                adapter = %self.adapter_id,
                "deaf controller recovery: power-cycling the Bluetooth adapter"
            ),
            (Problem::ControllerDeaf, Step::RestartDaemon) => warn!(
                "deaf controller recovery: restarting bluetoothd (systemd bluetooth.service)"
            ),
            (Problem::DiscoveryStuck, Step::CycleAdapter) => warn!(
                adapter = %self.adapter_id,
                "stuck discovery recovery: power-cycling the Bluetooth adapter \
                 (every light will drop and reconnect)"
            ),
            (Problem::DiscoveryStuck, Step::RestartDaemon) => warn!(
                "stuck discovery recovery: restarting bluetoothd (systemd bluetooth.service)"
            ),
            (Problem::LightUnreachable, Step::CycleAdapter) => warn!(
                light = %subject, adapter = %self.adapter_id,
                "unreachable light recovery: power-cycling the Bluetooth adapter \
                 (every light will drop and reconnect)"
            ),
            (Problem::LightUnreachable, Step::RestartDaemon) => warn!(
                light = %subject,
                "unreachable light recovery: restarting bluetoothd (systemd bluetooth.service)"
            ),
            (Problem::KernelStuck, Step::CycleAdapter) => warn!(
                adapter = %self.adapter_id,
                "stuck connection recovery: power-cycling the Bluetooth adapter \
                 (every light will drop and reconnect)"
            ),
            (Problem::KernelStuck, Step::RestartDaemon) => warn!(
                "stuck connection recovery: restarting bluetoothd (systemd bluetooth.service)"
            ),
        }
    }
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

#[cfg(target_os = "linux")]
mod platform {
    //! The two platform steps, spoken over the system bus on a connection of
    //! their own (opened for the call, closed after it) so a hung reply here
    //! can never occupy a slot on the bridge's main BLE connection.

    use std::time::Duration;

    use anyhow::{bail, Context, Result};
    use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
    use dbus::blocking::Connection;

    /// Generous: a reply to either call normally arrives within a second.
    const CALL_TIMEOUT: Duration = Duration::from_secs(15);
    /// Between power-off and power-on. Powering straight back on while the
    /// kernel is still tearing the links down has been seen to time out on the
    /// rig's Realtek dongle (reported as "Authentication Failed" — bluetoothd's
    /// rendering of the kernel's -ETIMEDOUT) during the very first live run of
    /// this ladder; in isolation the same cycle takes under half a second.
    const POWER_OFF_SETTLE: Duration = Duration::from_secs(3);
    /// Before the one retry of power-on.
    const POWER_ON_RETRY: Duration = Duration::from_secs(5);

    /// `HCIDEVDOWN`, `_IOW('H', 202, int)`, from `include/net/bluetooth/hci_sock.h`.
    pub(super) const HCIDEVDOWN: libc::c_ulong = 0x4004_48CA;

    /// Take adapter `index` down the way `hciconfig hciN down` does. Linux's
    /// ordinary power-off (what BlueZ's `Powered = false` asks for) first stops
    /// any discovery, and gives up if the controller refuses that, so a
    /// discovery stuck on a refused inquiry cancel also blocks the power-cycle
    /// that would clear it: BlueZ answers "Busy" (seen on .28, 2026-12-01). This
    /// path closes the device without asking the controller anything and
    /// resets the kernel's discovery state on the way. Needs CAP_NET_ADMIN.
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

    pub async fn power_cycle_adapter(adapter_id: &str) -> Result<()> {
        let path = super::adapter_object_path(adapter_id)?;
        let index = crate::controller::hci_index(adapter_id);
        tokio::task::spawn_blocking(move || -> Result<()> {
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
            std::thread::sleep(POWER_OFF_SETTLE);
            let mut powered_on = Ok(());
            for attempt in 1..=2 {
                powered_on = proxy
                    .set("org.bluez.Adapter1", "Powered", true)
                    .context("powering the adapter on");
                if powered_on.is_ok() {
                    break;
                }
                if attempt == 1 {
                    std::thread::sleep(POWER_ON_RETRY);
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

    pub async fn restart_bluetoothd() -> Result<()> {
        tokio::task::spawn_blocking(|| -> Result<()> {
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

    pub async fn power_cycle_adapter(_adapter_id: &str) -> Result<()> {
        bail!("adapter power-cycle is only implemented for BlueZ (Linux)")
    }

    pub async fn restart_bluetoothd() -> Result<()> {
        bail!("a Bluetooth daemon restart is only implemented for BlueZ (Linux)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn ladder_follows_the_mode_and_the_rate_limits() {
        use Step::*;
        let t0 = Instant::now();
        let fresh = History::default();

        // Off never touches anything, whatever the history.
        assert!(plan(RecoveryMode::Off, fresh, t0).is_empty());
        // Adapter-only stops at the power-cycle.
        assert_eq!(plan(RecoveryMode::Adapter, fresh, t0), vec![CycleAdapter]);
        // Auto escalates to the daemon restart if the cycle doesn't clear it.
        assert_eq!(plan(RecoveryMode::Auto, fresh, t0), vec![CycleAdapter, RestartDaemon]);

        // A cycle that just ran is not repeated — a second stale light found
        // seconds later goes straight to the next rung (Auto) or waits (Adapter).
        let just_cycled = History { last_adapter_cycle: Some(t0), last_daemon_restart: None };
        assert_eq!(plan(RecoveryMode::Auto, just_cycled, t0 + Duration::from_secs(30)), vec![RestartDaemon]);
        assert!(plan(RecoveryMode::Adapter, just_cycled, t0 + Duration::from_secs(30)).is_empty());
        // ...and is allowed again once its gap has passed (inclusive boundary).
        assert_eq!(
            plan(RecoveryMode::Adapter, just_cycled, t0 + ADAPTER_CYCLE_MIN_GAP),
            vec![CycleAdapter]
        );

        // Both rungs used recently: nothing to do until the gaps pass.
        let both = History { last_adapter_cycle: Some(t0), last_daemon_restart: Some(t0) };
        assert!(plan(RecoveryMode::Auto, both, t0 + Duration::from_secs(60)).is_empty());
        assert_eq!(plan(RecoveryMode::Auto, both, t0 + DAEMON_RESTART_MIN_GAP), vec![CycleAdapter, RestartDaemon]);

        // A clock that appears to run backwards saturates to "not due".
        assert!(plan(RecoveryMode::Auto, both, t0 - Duration::from_secs(1)).is_empty());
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

    #[tokio::test]
    async fn recover_checks_the_record_before_and_after_each_step() {
        use std::sync::atomic::{AtomicU32, Ordering};
        // Already clear: no step runs, nothing is recorded.
        let gate = StaleLinkRecovery::new(RecoveryMode::Auto, "hci0".into());
        let checks = AtomicU32::new(0);
        let outcome = gate
            .recover(Problem::StaleRecord, "t", |check| {
                assert_eq!(check, Check::Before, "nothing has run yet");
                checks.fetch_add(1, Ordering::SeqCst);
                async { false }
            })
            .await;
        assert!(matches!(outcome, Outcome::AlreadyClear));
        assert_eq!(checks.load(Ordering::SeqCst), 1);
        assert!(gate.state.lock().await.last_adapter_cycle.is_none());

        // Off: parks without touching anything, even though the record is stale.
        let gate = StaleLinkRecovery::new(RecoveryMode::Off, "hci0".into());
        let outcome = gate.recover(Problem::StaleRecord, "t", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::Disabled));
        assert!(gate.state.lock().await.last_adapter_cycle.is_none());

        // Rate-limited: both rungs ran a moment ago, so nothing is attempted.
        let gate = StaleLinkRecovery::new(RecoveryMode::Auto, "hci0".into());
        {
            let mut h = gate.state.lock().await;
            h.last_adapter_cycle = Some(Instant::now());
            h.last_daemon_restart = Some(Instant::now());
        }
        let outcome = gate.recover(Problem::StaleRecord, "t", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::RateLimited));
    }

    #[tokio::test]
    async fn a_blocked_scan_shares_the_gate_and_its_rate_limits() {
        // The discovery-scan escalation goes through the SAME fleet-wide gate as
        // the stale-record ladder: a power-cycle drops every light, so a stale
        // record and a blocked scan found moments apart must share one cycle,
        // never get one each.
        let gate = StaleLinkRecovery::new(RecoveryMode::Adapter, "hci0".into());
        gate.state.lock().await.last_adapter_cycle = Some(Instant::now());
        let outcome = gate.recover(Problem::ScanBlocked, "discovery scan", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::RateLimited), "{outcome:?}");

        // `off` means hands off for this problem too.
        let gate = StaleLinkRecovery::new(RecoveryMode::Off, "hci0".into());
        let outcome = gate.recover(Problem::ScanBlocked, "discovery scan", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::Disabled), "{outcome:?}");
        assert!(gate.state.lock().await.last_adapter_cycle.is_none());

        // And a scan that starts on the re-check runs nothing at all.
        let gate = StaleLinkRecovery::new(RecoveryMode::Auto, "hci0".into());
        let outcome = gate.recover(Problem::ScanBlocked, "discovery scan", |_| async { false }).await;
        assert!(matches!(outcome, Outcome::AlreadyClear), "{outcome:?}");
        assert!(gate.state.lock().await.last_adapter_cycle.is_none());
    }

    #[tokio::test]
    async fn a_stalled_controller_shares_the_gate_and_its_rate_limits() {
        // A stale record found moments before a stall must not earn a second
        // power-cycle, and `off` means hands off here too.
        let gate = StaleLinkRecovery::new(RecoveryMode::Adapter, "hci0".into());
        gate.state.lock().await.last_adapter_cycle = Some(Instant::now());
        let outcome = gate.recover(Problem::ControllerStalled, "controller", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::RateLimited), "{outcome:?}");

        let gate = StaleLinkRecovery::new(RecoveryMode::Off, "hci0".into());
        let outcome = gate.recover(Problem::ControllerStalled, "controller", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::Disabled), "{outcome:?}");
        assert!(gate.state.lock().await.last_adapter_cycle.is_none());

        // Data from a light before anything ran: nothing runs.
        let gate = StaleLinkRecovery::new(RecoveryMode::Auto, "hci0".into());
        let outcome = gate.recover(Problem::ControllerStalled, "controller", |_| async { false }).await;
        assert!(matches!(outcome, Outcome::AlreadyClear), "{outcome:?}");
        assert!(gate.state.lock().await.last_adapter_cycle.is_none());
    }

    #[tokio::test]
    async fn a_stuck_discovery_shares_the_gate_and_its_rate_limits() {
        let gate = StaleLinkRecovery::new(RecoveryMode::Adapter, "hci0".into());
        gate.state.lock().await.last_adapter_cycle = Some(Instant::now());
        let outcome = gate.recover(Problem::DiscoveryStuck, "controller", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::RateLimited), "{outcome:?}");

        let gate = StaleLinkRecovery::new(RecoveryMode::Off, "hci0".into());
        let outcome = gate.recover(Problem::DiscoveryStuck, "controller", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::Disabled), "{outcome:?}");
        assert!(gate.state.lock().await.last_adapter_cycle.is_none());
    }

    #[tokio::test]
    async fn a_single_step_follows_the_mode_and_the_shared_rate_limits() {
        // `off` runs nothing; `adapter` never restarts the daemon.
        let gate = StaleLinkRecovery::new(RecoveryMode::Off, "hci0".into());
        for step in [Step::CycleAdapter, Step::RestartDaemon] {
            assert_eq!(gate.recover_step(Problem::LightUnreachable, "TL21C", step).await, StepOutcome::Disabled);
        }
        let gate = StaleLinkRecovery::new(RecoveryMode::Adapter, "hci0".into());
        assert_eq!(
            gate.recover_step(Problem::LightUnreachable, "TL21C", Step::RestartDaemon).await,
            StepOutcome::Disabled
        );
        assert!(gate.state.lock().await.last_daemon_restart.is_none());

        // A cycle another problem ran a moment ago counts here too.
        let gate = StaleLinkRecovery::new(RecoveryMode::Auto, "hci0".into());
        gate.state.lock().await.last_adapter_cycle = Some(Instant::now());
        assert_eq!(
            gate.recover_step(Problem::LightUnreachable, "TL21C", Step::CycleAdapter).await,
            StepOutcome::RateLimited
        );
        gate.state.lock().await.last_daemon_restart = Some(Instant::now());
        assert_eq!(
            gate.recover_step(Problem::LightUnreachable, "TL21C", Step::RestartDaemon).await,
            StepOutcome::RateLimited
        );
    }

    #[test]
    fn only_a_controller_fault_gets_a_long_settle() {
        // The other two re-check once, at SETTLE, as they always have.
        assert_eq!(Problem::StaleRecord.settle_limit(), SETTLE);
        assert_eq!(Problem::ScanBlocked.settle_limit(), SETTLE);
        assert_eq!(Problem::LightUnreachable.settle_limit(), SETTLE);
        // Long enough for the slowest measured reconnect after a power-cycle
        // (49 s), since escalating too early restarts bluetoothd for nothing.
        assert!(Problem::ControllerStalled.settle_limit() > Duration::from_secs(49));
        // A deaf controller is judged cleared by a light reconnecting, too.
        assert!(Problem::ControllerDeaf.settle_limit() > Duration::from_secs(49));
        // A stuck discovery needs scans after the step, one every ~23 s.
        assert!(Problem::DiscoveryStuck.settle_limit() > Duration::from_secs(49));
    }

    #[tokio::test]
    async fn rate_limits_survive_a_restart_through_the_shared_history() {
        // Each bridge run builds a new gate (the adapter id may have changed);
        // the history is the process's, so a cycle the last run did still
        // counts. A fresh history per run would grant a new power-cycle after
        // every restart.
        let history = SharedHistory::default();
        let first = StaleLinkRecovery::with_history(RecoveryMode::Adapter, "hci0".into(), history.clone());
        first.state.lock().await.last_adapter_cycle = Some(Instant::now());
        drop(first);

        let next_run = StaleLinkRecovery::with_history(RecoveryMode::Adapter, "hci1".into(), history.clone());
        let outcome = next_run.recover(Problem::ScanBlocked, "discovery scan", |_| async { true }).await;
        assert!(matches!(outcome, Outcome::RateLimited), "{outcome:?}");

        // `new` still gives a gate a history of its own.
        let separate = StaleLinkRecovery::new(RecoveryMode::Adapter, "hci0".into());
        assert!(separate.state.lock().await.last_adapter_cycle.is_none());
    }
}
