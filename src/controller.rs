//! Is the Bluetooth controller still passing traffic?
//!
//! On 2026-11-03 the rig's USB dongle stopped passing LE data and the fleet sat
//! dark for seven hours while the bridge reported "4 of 5 lights connected" and
//! logged nothing. Nothing the bridge could see said otherwise:
//!
//! - the kernel logged `link tx timeout` / `killing stalled connection`, but its
//!   disconnects never completed, so BlueZ kept every light `Connected: yes`;
//! - writes are write-without-response, and bluetoothd answers "success" as soon
//!   as it has queued one, so every write looked fine;
//! - BlueZ exports no readable characteristic for these fixtures, so the
//!   GATT-read probe that catches this on Windows has nothing to read
//!   (`light.rs`), and reply-gating was removed because deaf fixtures and wedged
//!   ones made it recycle healthy links.
//!
//! What cannot be faked is the kernel's own count of ACL packets sent to the
//! controller. It stops the moment the controller stops handing back transmit
//! credits, and it is shared by every light on the adapter, so it needs nothing
//! from any fixture. A stall is therefore: **the platform keeps accepting writes
//! while not one packet leaves the adapter for [`STALL_AFTER`].**
//!
//! That goes to the same fleet-wide gate as every other adapter-level fault
//! (`recovery.rs`), which is what cleared the incident by hand. Whether a step
//! worked is judged by data coming back from a light ([`Counters::acl_rx`]): a
//! reset controller has fresh transmit credits, so a few packets leaving it
//! prove nothing.
//!
//! # A controller that stops hearing (2026-11-11)
//!
//! The stall rule above needs a live session to judge. On 2026-11-11 the
//! replacement adapter (a StarTech AV53C1, the same RTL8761B family) stalled the
//! same way, but this time BlueZ reported the kernel's disconnects, every session
//! ended inside [`STALL_AFTER`], and with no session left there was nothing to
//! judge. The controller then sat for six hours answering every command while
//! hearing nothing: a btmon capture showed zero LE advertising reports in 55 s,
//! including an 8 s active scan, in a house full of BLE devices. Scans started
//! fine and every D-Bus call succeeded, so no other check saw it either; every
//! connect timed out, 2,319 of them.
//!
//! So the kernel's advertising reports are counted too (a raw HCI socket,
//! filtered to LE meta events: nothing the controller is asked to do changes).
//! **No report from any device for [`DEAF_AFTER`] while no light has a session**
//! is a deaf controller, and goes to the same gate. Gating on "no session" makes
//! a false alarm free: the only way a working controller hears nothing for three
//! minutes is every light off with no other BLE device in range, and then a
//! power-cycle drops nothing.
//!
//! # Discovery that never reaches the controller (2026-12-01)
//!
//! From 2026-11-15 to 12-01 two lights could not reconnect while the other two
//! stayed up. The kernel's discovery state had stuck at "stopping" after the
//! controller refused an inquiry cancel (`Opcode 0x0402 failed: -16`), and in
//! that state Linux runs no background scan, so a connect waits for an
//! advertisement it will never be shown. BlueZ still answered every scan start
//! with success, sessions were live, data was flowing: the checks above all
//! read healthy. What did not move for sixteen days was the kernel's count of
//! commands sent to the controller.
//!
//! A discovery start that BlueZ accepts puts commands on the wire to the
//! controller within moments (scan parameters, scan enable), and so does every
//! scan that ends. So **scans accepted while not one command reaches the
//! controller for [`DISCOVERY_STUCK_AFTER`]** is a stuck host stack, and goes to
//! the same gate. An adapter power-cycle resets the kernel's discovery state;
//! it is what cleared the incident by hand. Whether a step worked is judged by
//! scans accepted after it putting commands on the wire again.
//!
//! # A link the kernel has given up on (2026-12-09)
//!
//! A stall shorter than [`STALL_AFTER`] slips past the rule above, and on
//! 2026-12-09 one did real harm. The controller stopped for about 52 s; the
//! kernel gave up on the three connected lights (`link tx timeout`, `killing
//! stalled connection`) and asked to drop them, and those disconnects timed out
//! too. Linux 6.1 never cleans up after that: two of the connections sat at
//! `BT_DISCONN` for good, while BlueZ, never told, kept both lights `Connected:
//! yes`. The controller recovered, traffic moved again, and every check read
//! healthy; one of the two lights ignored the guest-bedroom button for hours.
//!
//! So [`watch`] also reads the kernel's connection list (what `hcitool con`
//! prints; reading it asks nothing of the controller) into [`KernelLinks`], and
//! each light's session compares it with what the platform says
//! (`light.rs`). A light the platform calls connected while the kernel has had
//! no working link to it for a while has a stale platform record, proven
//! rather than guessed, and goes to the same gate.
//!
//! Linux only. On Windows the GATT-read probe works, and there is no such
//! counter to read.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, error, info, trace, warn};

use crate::ble;
use crate::recovery::{Check, Outcome, Problem, StaleLinkRecovery};
use crate::scan::ScanCoordinator;

/// How long writes may go unsent before the controller counts as stalled. Twice
/// the kernel's own 45 s timer, which it sets just above the longest legal link
/// supervision timeout: by then the kernel's stall handling has already fired
/// and had as long again to work, so a slow or dying link cannot reach this on
/// a controller that is still working.
pub const STALL_AFTER: Duration = Duration::from_secs(90);
/// How often the counters (and the connection list) are read. Reading them
/// does not touch the controller.
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(5);
/// While stalled, how soon to try again after the ladder ran out or is turned
/// off. Retrying costs nothing the stall has not already cost, since no light
/// is being reached, and a transport fault can clear long after the first try.
const RETRY_AFTER: Duration = Duration::from_secs(600);
/// While stalled, how soon to ask again when the gate says every step ran too
/// recently.
const RATE_LIMITED_RETRY: Duration = Duration::from_secs(15);
/// How long the controller may hear no advertisement from any device, while no
/// light has a session, before it counts as deaf. Every disconnected light keeps
/// a scan going (the kernel's passive scan for a pending connect, and the
/// coordinator's active bursts), and a working controller reports the first
/// advertisement within seconds; three minutes rides out an adapter
/// power-cycle, a bluetoothd restart and the bridge's own restart.
pub const DEAF_AFTER: Duration = Duration::from_secs(180);
/// While deaf, how soon to try again after the ladder ran out or is turned off.
/// Longer than a stall's retry: the one way to be wrong here is a site with
/// every light off and nothing else transmitting, which should not earn a
/// power-cycle every ten minutes for days.
const DEAF_RETRY_AFTER: Duration = Duration::from_secs(1800);
/// How long accepted discovery scans may go without one command reaching the
/// controller before discovery counts as stuck. A healthy start sends commands
/// at once, and the coordinator starts a burst every `scan_window_secs +
/// scan_pause_secs` (23 s by default) while any light is missing, so a working
/// stack moves the count many times over in this window.
pub const DISCOVERY_STUCK_AFTER: Duration = Duration::from_secs(180);
/// While stuck: how soon to try again after the ladder ran out or is turned off.
const DISCOVERY_RETRY_AFTER: Duration = Duration::from_secs(600);
/// A stuck discovery that comes back this soon after being cleared counts as
/// the same episode, and each such return doubles the wait before the next
/// reset (from [`DISCOVERY_REFLAP_MIN`], at most [`DISCOVERY_REFLAP_MAX`]), so
/// a fault the reset only clears for a moment cannot cost a power-cycle every
/// few minutes for ever.
const DISCOVERY_REFLAP_WINDOW: Duration = Duration::from_secs(900);
const DISCOVERY_REFLAP_MIN: Duration = Duration::from_secs(300);
const DISCOVERY_REFLAP_MAX: Duration = Duration::from_secs(3600);

/// The kernel's packet counters for one adapter. They survive an adapter
/// power-cycle, but only ever compare them for equality: they are 32-bit and
/// the kernel can reset them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// ACL packets handed to the controller.
    pub acl_tx: u32,
    /// ACL packets received from the controller, that is, data from a light.
    pub acl_rx: u32,
    /// HCI commands sent to the controller.
    pub cmd_tx: u32,
    /// The kernel has a classic inquiry marked as running (`hciconfig` shows
    /// `INQUIRY`). Logged as evidence; no decision rests on it.
    pub inquiry: bool,
}

/// What the service status line should say about the controller, shared with
/// the status reporter (`bridge.rs`).
#[derive(Debug, Default)]
pub struct Health {
    /// Stalled or deaf: no light is being reached.
    pub stalled: AtomicBool,
    /// Discovery is stuck: connected lights work, missing ones cannot return.
    pub discovery_stuck: AtomicBool,
}

/// One reading of everything the stall decision depends on.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub counters: Counters,
    /// [`ble::writes_accepted`].
    pub writes: u64,
    /// How many lights have a live session.
    pub sessions: usize,
}

/// What one sample means. See [`StallTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    /// Nothing to act on or report.
    Steady,
    /// Writes have gone unsent for at least the limit.
    Stalled { quiet_for: Duration, writes: u64 },
    /// Data came back from a light after a stall was reported.
    Moving { after: Duration },
}

/// Writes seen with no packet leaving the adapter since.
#[derive(Debug, Clone, Copy)]
struct Waiting {
    since: Instant,
    /// [`Sample::writes`] when the wait began.
    writes: u64,
}

/// Turns samples into edges. Pure: `now` is an input, so the rule is testable
/// without a clock or an adapter.
///
/// A wait needs a LATER write to count, on top of the time limit. The accepted
/// count and the packet counter are not read atomically with each other, and a
/// write can lose a race with its link going down, so a single unsent write is
/// not evidence; another one, at least a sample later, with still no packet out
/// is.
#[derive(Debug, Default)]
pub struct StallTracker {
    last: Option<Counters>,
    /// [`Sample::writes`] when a packet last left the adapter.
    writes_sent: u64,
    waiting: Option<Waiting>,
    stalled_since: Option<Instant>,
}

impl StallTracker {
    pub fn observe(&mut self, s: Sample, now: Instant, limit: Duration) -> Edge {
        let Some(last) = self.last.replace(s.counters) else {
            self.writes_sent = s.writes;
            return Edge::Steady;
        };
        let tx_moved = s.counters.acl_tx != last.acl_tx;
        if tx_moved {
            self.writes_sent = s.writes;
            self.waiting = None;
        }
        // Only data from a light ends a reported stall. Packets going out prove
        // nothing: a controller reset by the ladder has fresh transmit credits,
        // and lights retrying their connections spend them on a controller that
        // may still pass nothing back.
        if let Some(since) = self.stalled_since {
            if s.counters.acl_rx == last.acl_rx {
                return Edge::Steady;
            }
            self.stalled_since = None;
            return Edge::Moving { after: now.saturating_duration_since(since) };
        }
        // With no live session there is no link to judge, and whatever was
        // waiting went down with the link.
        if s.sessions == 0 {
            self.writes_sent = s.writes;
            self.waiting = None;
            return Edge::Steady;
        }
        if s.writes <= self.writes_sent {
            return Edge::Steady;
        }
        let wait = *self.waiting.get_or_insert(Waiting { since: now, writes: s.writes });
        let quiet_for = now.saturating_duration_since(wait.since);
        if quiet_for < limit || s.writes <= wait.writes {
            return Edge::Steady;
        }
        self.stalled_since = Some(now);
        Edge::Stalled { quiet_for, writes: s.writes - self.writes_sent }
    }

    /// Whether a stall has been reported and traffic has not moved since.
    pub fn stalled(&self) -> bool {
        self.stalled_since.is_some()
    }

    /// Start over: the next sample is a new baseline.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

/// What one reading of the advertising-report count means. See [`DeafTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeafEdge {
    /// Nothing to act on or report.
    Steady,
    /// No advertisement heard, and no light connected, for at least the limit.
    Deaf { silent_for: Duration },
    /// An advertisement arrived after deafness was reported.
    Hearing { after: Duration },
}

/// Turns advertising-report counts into edges. Pure, like [`StallTracker`].
///
/// Only a report ends a reported deafness, never a session appearing: a session
/// can be a stale platform record (see `recovery.rs`), and a light that really
/// reconnected was heard advertising first.
#[derive(Debug, Default)]
pub struct DeafTracker {
    last: Option<u64>,
    silent_since: Option<Instant>,
    deaf_since: Option<Instant>,
}

impl DeafTracker {
    /// `reports` is the cumulative count of advertising reports; only compared
    /// for equality. `sessions` is how many lights have a live session.
    pub fn observe(&mut self, reports: u64, sessions: usize, now: Instant, limit: Duration) -> DeafEdge {
        let heard = self.last.replace(reports).is_some_and(|last| last != reports);
        if heard {
            self.silent_since = None;
            return match self.deaf_since.take() {
                Some(since) => DeafEdge::Hearing { after: now.saturating_duration_since(since) },
                None => DeafEdge::Steady,
            };
        }
        if self.deaf_since.is_some() {
            return DeafEdge::Steady;
        }
        // A connected light is not advertising, and the stall check judges its
        // link; and with a light connected, a power-cycle would cost something.
        if sessions > 0 {
            self.silent_since = None;
            return DeafEdge::Steady;
        }
        let since = *self.silent_since.get_or_insert(now);
        let silent_for = now.saturating_duration_since(since);
        if silent_for < limit {
            return DeafEdge::Steady;
        }
        self.deaf_since = Some(now);
        DeafEdge::Deaf { silent_for }
    }

    /// Whether deafness has been reported and nothing has been heard since.
    pub fn deaf(&self) -> bool {
        self.deaf_since.is_some()
    }

    /// Start over: the next reading is a new baseline.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

/// What one reading means for discovery. See [`DiscoveryTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryEdge {
    /// Nothing to act on or report.
    Steady,
    /// Discovery scans have been accepted with no command reaching the
    /// controller for at least the limit.
    Stuck { quiet_for: Duration, starts: u64 },
    /// A command reached the controller after a stuck discovery was reported.
    Moving { after: Duration },
}

/// Turns command counts and accepted discovery starts into edges. Pure, like
/// [`StallTracker`], and built the same way: a wait begins at the first reading
/// that shows a start no command followed, and it takes two more starts on top
/// of the time limit, because the start count and the kernel's counter are not
/// read atomically.
#[derive(Debug, Default)]
pub struct DiscoveryTracker {
    last_cmd: Option<u32>,
    /// [`crate::ble::discovery_starts`] when a command last reached the controller.
    starts_sent: u64,
    /// When the wait began, and the start count then.
    waiting: Option<(Instant, u64)>,
    stuck_since: Option<Instant>,
}

impl DiscoveryTracker {
    /// `cmd_tx` is the kernel's count of commands sent; `starts` the count of
    /// discovery scans the platform accepted. Both only compared, never
    /// subtracted across a reset.
    pub fn observe(&mut self, cmd_tx: u32, starts: u64, now: Instant, limit: Duration) -> DiscoveryEdge {
        let Some(last) = self.last_cmd.replace(cmd_tx) else {
            self.starts_sent = starts;
            return DiscoveryEdge::Steady;
        };
        if cmd_tx != last {
            self.starts_sent = starts;
            self.waiting = None;
            return match self.stuck_since.take() {
                Some(since) => DiscoveryEdge::Moving { after: now.saturating_duration_since(since) },
                None => DiscoveryEdge::Steady,
            };
        }
        if self.stuck_since.is_some() || starts <= self.starts_sent {
            return DiscoveryEdge::Steady;
        }
        let (since, first) = *self.waiting.get_or_insert((now, starts));
        let quiet_for = now.saturating_duration_since(since);
        if quiet_for < limit || starts < first.saturating_add(2) {
            return DiscoveryEdge::Steady;
        }
        self.stuck_since = Some(now);
        DiscoveryEdge::Stuck { quiet_for, starts: starts - self.starts_sent }
    }

    /// Whether a stuck discovery has been reported and no command has moved since.
    pub fn stuck(&self) -> bool {
        self.stuck_since.is_some()
    }

    /// Start over: the next reading is a new baseline.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

/// One reading of what a discovery recovery step is judged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryReading {
    pub cmd_tx: u32,
    pub starts: u64,
    /// Lights with a live session.
    pub sessions: usize,
}

/// Judges a discovery recovery request (see [`Check`]). Before anything runs,
/// it is still stuck if no command has been sent since the decision. After a
/// step, the first look is only a baseline: the step's own commands (a
/// power-cycle sends dozens) prove nothing about discovery. From then on it is
/// cleared when a scan accepted after the baseline was followed by a command,
/// or when more lights are connected than at the decision (a missing light came
/// back, which is the whole point, and with every light back no scan is needed
/// to prove anything). Pure apart from its own state.
#[derive(Debug)]
pub struct DiscoveryJudge {
    decision: DiscoveryReading,
    baseline: Option<DiscoveryReading>,
}

impl DiscoveryJudge {
    pub fn new(decision: DiscoveryReading) -> Self {
        Self { decision, baseline: None }
    }

    /// true = discovery is still stuck.
    pub fn still_stuck(&mut self, check: Check, now: DiscoveryReading) -> bool {
        if now.sessions > self.decision.sessions {
            return false;
        }
        match check {
            Check::Before => now.cmd_tx == self.decision.cmd_tx,
            Check::After { first: true, .. } => {
                self.baseline = Some(now);
                true
            }
            Check::After { first: false, .. } => match self.baseline {
                Some(base) => !(now.starts > base.starts && now.cmd_tx != base.cmd_tx),
                None => {
                    self.baseline = Some(now);
                    true
                }
            },
        }
    }
}

/// How long to hold off the next discovery reset after a stuck discovery came
/// back `quick_returns` times in a row soon after being cleared: 0 = no hold.
/// Pure.
pub fn reflap_hold(quick_returns: u32) -> Duration {
    if quick_returns == 0 {
        return Duration::ZERO;
    }
    let factor = 1u32.checked_shl(quick_returns - 1).unwrap_or(u32::MAX);
    DISCOVERY_REFLAP_MIN.saturating_mul(factor).min(DISCOVERY_REFLAP_MAX)
}

/// HCI packet type of an event, the first byte of everything a raw HCI socket
/// delivers.
const HCI_EVENT_PKT: u8 = 0x04;
/// The LE Meta event, which carries every LE advertising report.
const EVT_LE_META: u8 = 0x3E;
/// LE Advertising Report, LE Directed Advertising Report, LE Extended
/// Advertising Report (Core spec Vol 4 Part E 7.7.65.2 / .11 / .13). The
/// StarTech and the UB500 both use the extended form.
const ADV_SUBEVENTS: [u8; 3] = [0x02, 0x0B, 0x0D];

/// Whether one packet read from a raw HCI socket is an advertising report.
/// Pure: `[type, event, length, subevent, ...]`.
pub fn is_adv_report(packet: &[u8]) -> bool {
    matches!(packet, [HCI_EVENT_PKT, EVT_LE_META, _, sub, ..] if ADV_SUBEVENTS.contains(sub))
}

/// The advertiser addresses in one packet read from a raw HCI socket, in the
/// controller's byte order (least significant byte first). One advertising
/// event can carry several reports; anything else yields none. Pure.
pub fn adv_addresses(packet: &[u8]) -> Vec<[u8; 6]> {
    let &[HCI_EVENT_PKT, EVT_LE_META, _, sub, count, ..] = packet else { return Vec::new() };
    let mut found = Vec::new();
    let mut at = 5;
    for _ in 0..count {
        // Each report starts with its event type (1 byte, 2 in the extended
        // form) and the address type; then the address.
        let (addr_at, len) = match sub {
            // Legacy: type, address type, address, data length, data, RSSI.
            0x02 => (at + 2, packet.get(at + 8).map(|&n| 10 + usize::from(n))),
            // Directed: a fixed 16 bytes.
            0x0B => (at + 2, Some(16)),
            // Extended: 24 fixed bytes, the last of them the data length, then the data.
            0x0D => (at + 3, packet.get(at + 23).map(|&n| 24 + usize::from(n))),
            _ => return found,
        };
        let (Some(addr), Some(len)) = (packet.get(addr_at..addr_at + 6), len) else { break };
        found.push(addr.try_into().expect("six bytes"));
        at += len;
    }
    found
}

/// When each configured light was last heard advertising, as the controller
/// reported it (the raw HCI socket, below BlueZ). Tells a light that has gone
/// quiet (switched off, battery flat, out of range) from one that is right
/// there but cannot be connected to: only the second is the stack's fault.
#[derive(Debug, Default)]
pub struct Heard {
    /// The configured lights, in the controller's byte order.
    watched: Vec<[u8; 6]>,
    last: std::sync::Mutex<std::collections::HashMap<[u8; 6], Instant>>,
}

impl Heard {
    /// `macs` as written in the config (most significant byte first).
    pub fn new(macs: impl IntoIterator<Item = [u8; 6]>) -> Self {
        let watched = macs
            .into_iter()
            .map(|mut m| {
                m.reverse();
                m
            })
            .collect();
        Self { watched, last: Default::default() }
    }

    /// Note every configured light advertising in `packet`, heard at `now`.
    pub fn note(&self, packet: &[u8], now: Instant) {
        let mut last = None;
        for addr in adv_addresses(packet) {
            if self.watched.contains(&addr) {
                last.get_or_insert_with(|| self.last.lock().unwrap_or_else(|p| p.into_inner()))
                    .insert(addr, now);
            }
        }
    }

    /// When the light with config MAC `mac` was last heard, if ever.
    pub fn last(&self, mut mac: [u8; 6]) -> Option<Instant> {
        mac.reverse();
        self.last.lock().unwrap_or_else(|p| p.into_inner()).get(&mac).copied()
    }
}

/// One connection the kernel holds, from its connection list (`hcitool con`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelConn {
    /// The remote address, most significant byte first, as in the config.
    pub addr: [u8; 6],
    pub handle: u16,
    /// The kernel's state for it (`include/net/bluetooth/bluetooth.h`):
    /// 1 connected, 5 and 6 connecting, 7 being set up, 8 disconnecting, 9 closed.
    pub state: u16,
}

/// `BT_CONNECTED` and `BT_CONFIG`: the states of a link that carries data.
/// Every other one (connecting, disconnecting, closed) carries none.
const LINK_UP_STATES: [u16; 2] = [1, 7];
/// `BT_DISCONN`.
pub const BT_DISCONN: u16 = 8;

/// What the kernel says about one light's link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkView {
    /// A connection to it that carries data.
    Up,
    /// No connection to it carries data: `state` is the first one's, or `None`
    /// when the kernel holds no connection to it at all.
    Down { state: Option<u16> },
}

/// The kernel's view of the link to `mac` (config byte order). Pure.
pub fn link_view(conns: &[KernelConn], mac: [u8; 6]) -> LinkView {
    let mut first = None;
    for c in conns.iter().filter(|c| c.addr == mac) {
        if LINK_UP_STATES.contains(&c.state) {
            return LinkView::Up;
        }
        first.get_or_insert(c.state);
    }
    LinkView::Down { state: first }
}

/// One reading of a light's link: what the kernel said, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkReading {
    pub at: Instant,
    pub view: LinkView,
}

/// A connection-list reading older than this says nothing: two reads in a row
/// have gone missing.
pub const LINKS_MAX_AGE: Duration = Duration::from_secs(15);

/// Whether the kernel holds a connection to `mac` stuck closing: one at
/// `BT_DISCONN`, and none that works. Pure.
pub fn stuck_closing(conns: &[KernelConn], mac: [u8; 6]) -> bool {
    conns.iter().any(|c| c.addr == mac && c.state == BT_DISCONN) && link_view(conns, mac) != LinkView::Up
}

/// How long the kernel may hold a configured light's connection stuck closing
/// before the adapter is reset for it. A connection closes within the link's
/// supervision timeout (32 s at the very most, 4 s for these lights). Linux
/// 6.1 never gives up on one whose Disconnection Complete never came, and
/// while it holds it, every new connect to that light attaches to the dying
/// connection and never completes: seen on .28 on 2026-12-09 after a stall,
/// every `Connect` unanswered until a power-cycle. On 2026-12-09 the same
/// state also sat behind the TL21C's unanswered connects.
pub const STUCK_CLOSING_AFTER: Duration = Duration::from_secs(120);
/// While a stuck connection survives every permitted step, how soon to try
/// again.
const STUCK_RETRY_AFTER: Duration = Duration::from_secs(600);
/// How long a recovery check waits for a connection-list reading taken after
/// it began: one read period, and some.
pub(crate) const FRESH_READING_WAIT: Duration = Duration::from_secs(8);

/// Which configured lights' connections the kernel has held stuck closing,
/// and since when, by the readings' own time. Pure: only a reading newer than
/// the last one moves it.
#[derive(Debug, Default)]
pub struct StuckClosing {
    since: std::collections::HashMap<[u8; 6], Instant>,
    last_at: Option<Instant>,
}

impl StuckClosing {
    pub fn observe(&mut self, at: Instant, conns: &[KernelConn], watched: &[[u8; 6]]) {
        if self.last_at.is_some_and(|t| at <= t) {
            return;
        }
        self.last_at = Some(at);
        for &mac in watched {
            if stuck_closing(conns, mac) {
                self.since.entry(mac).or_insert(at);
            } else {
                self.since.remove(&mac);
            }
        }
    }

    /// The lights stuck for at least `limit` as of the last reading, with
    /// since when, in address order.
    pub fn stuck(&self, limit: Duration) -> Vec<([u8; 6], Instant)> {
        let Some(at) = self.last_at else { return Vec::new() };
        let mut found: Vec<_> = self
            .since
            .iter()
            .filter(|(_, &since)| at.saturating_duration_since(since) >= limit)
            .map(|(&mac, &since)| (mac, since))
            .collect();
        found.sort();
        found
    }

    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

/// The kernel's connection list as [`watch`] last read it, shared with the
/// light actors. Empty off Linux, and while it cannot be read.
#[derive(Debug, Default)]
pub struct KernelLinks {
    reading: Mutex<Option<(Instant, Vec<KernelConn>)>>,
}

impl KernelLinks {
    pub fn store(&self, at: Instant, conns: Vec<KernelConn>) {
        *self.reading.lock().unwrap_or_else(|p| p.into_inner()) = Some((at, conns));
    }

    pub fn forget(&self) {
        *self.reading.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// When the list was last read; `None` while nothing is reading it (off
    /// Linux, or it cannot be read).
    pub fn read_at(&self) -> Option<Instant> {
        self.reading.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|(at, _)| *at)
    }

    /// The whole latest reading, if it is at most [`LINKS_MAX_AGE`] old.
    pub fn list(&self, now: Instant) -> Option<(Instant, Vec<KernelConn>)> {
        let held = self.reading.lock().unwrap_or_else(|p| p.into_inner());
        let (at, conns) = held.as_ref()?;
        (now.saturating_duration_since(*at) <= LINKS_MAX_AGE).then(|| (*at, conns.clone()))
    }

    /// A reading taken at or after `asked`, waiting up to
    /// [`FRESH_READING_WAIT`] for one.
    pub async fn fresh_list(&self, asked: Instant) -> Option<Vec<KernelConn>> {
        loop {
            let now = Instant::now();
            if let Some((at, conns)) = self.list(now) {
                if at >= asked {
                    return Some(conns);
                }
            }
            if now.saturating_duration_since(asked) >= FRESH_READING_WAIT || self.read_at().is_none() {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// The latest reading of the link to `mac`, if there is one taken at or
    /// after `since` and at most [`LINKS_MAX_AGE`] before `now`.
    pub fn latest(&self, mac: [u8; 6], now: Instant, since: Instant) -> Option<LinkReading> {
        let held = self.reading.lock().unwrap_or_else(|p| p.into_inner());
        reading_of(held.as_ref(), mac, now, since, LINKS_MAX_AGE)
    }
}

/// [`KernelLinks::latest`], pure.
fn reading_of(
    held: Option<&(Instant, Vec<KernelConn>)>,
    mac: [u8; 6],
    now: Instant,
    since: Instant,
    max_age: Duration,
) -> Option<LinkReading> {
    let (at, conns) = held?;
    if *at < since || now.saturating_duration_since(*at) > max_age {
        return None;
    }
    Some(LinkReading { at: *at, view: link_view(conns, mac) })
}

/// How long a connection-list read may keep the controller check waiting. The
/// kernel takes the device lock for it, so unlike the counters it could wait;
/// a read still running is picked up on a later tick.
const CONN_READ_WAIT: Duration = Duration::from_secs(2);

/// Reads the kernel's connection list off the async runtime, one read at a time.
struct ConnReader {
    index: u16,
    pending: Option<tokio::task::JoinHandle<std::io::Result<Option<Vec<KernelConn>>>>>,
}

impl ConnReader {
    fn new(index: u16) -> Self {
        Self { index, pending: None }
    }

    /// The finished read, or `None` while it is still running.
    async fn read(&mut self) -> Option<std::io::Result<Option<Vec<KernelConn>>>> {
        let index = self.index;
        let handle = self
            .pending
            .get_or_insert_with(|| tokio::task::spawn_blocking(move || platform::connections(index)));
        let joined = tokio::time::timeout(CONN_READ_WAIT, handle).await.ok()?;
        self.pending = None;
        Some(joined.unwrap_or_else(|e| Err(std::io::Error::other(e))))
    }
}

/// Reads the kernel's connection list into [`KernelLinks`] every
/// [`CHECK_EVERY`], in a task of its own, which ends when this is dropped. Its
/// own task so that nothing else can hold it up: the controller checks' own
/// recovery can take minutes, and that is exactly when the light actors judge
/// their links by it.
pub struct LinkReader {
    task: tokio::task::JoinHandle<()>,
}

impl LinkReader {
    pub fn spawn(adapter: String, index: u16, links: Arc<KernelLinks>) -> Self {
        Self { task: tokio::spawn(read_links(adapter, index, links)) }
    }
}

impl Drop for LinkReader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_links(adapter: String, index: u16, links: Arc<KernelLinks>) {
    let mut tick = interval(CHECK_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut reader = ConnReader::new(index);
    let mut unreadable = false;
    loop {
        tick.tick().await;
        match reader.read().await {
            Some(Ok(Some(conns))) => {
                if unreadable {
                    unreadable = false;
                    info!(adapter = %adapter, "the kernel's connection list can be read again; lights whose link it has dropped are noticed again");
                }
                links.store(Instant::now(), conns);
            }
            // The adapter has gone; the presence check deals with that.
            Some(Ok(None)) => links.forget(),
            Some(Err(e)) => {
                links.forget();
                if !unreadable {
                    unreadable = true;
                    warn!(
                        adapter = %adapter, error = %e,
                        "cannot read the kernel's connection list — a light whose link the kernel \
                         has dropped while the platform still reports it connected will not be \
                         noticed until this clears"
                    );
                }
            }
            // Still reading; the last reading ages out by itself.
            None => debug!(adapter = %adapter, "the kernel's connection list is taking a while to read"),
        }
    }
}

/// The kernel's device index for a BlueZ adapter id such as `hci0`.
pub fn hci_index(adapter_id: &str) -> Option<u16> {
    adapter_id.strip_prefix("hci")?.parse().ok()
}

/// Watch adapter `index` for the life of the bridge run, and hand a stalled or
/// deaf controller, a stuck discovery, or a light's connection stuck closing,
/// to the recovery gate. `health` mirrors the verdicts for the service status
/// line; `links` gets the kernel's connection list for the light actors;
/// `lights` are the configured lights (MAC, label).
#[allow(clippy::too_many_arguments)] // one plumbing entry point, one call site
pub async fn watch(
    adapter: String,
    index: u16,
    scan: Arc<ScanCoordinator>,
    recovery: Arc<StaleLinkRecovery>,
    health: Arc<Health>,
    heard: Arc<Heard>,
    links: Arc<KernelLinks>,
    lights: Vec<([u8; 6], String)>,
) {
    // Reads the kernel's connection list from here on; stops when this future
    // is dropped (the bridge run ends).
    let _links = LinkReader::spawn(adapter.clone(), index, links.clone());
    let watched: Vec<[u8; 6]> = lights.iter().map(|(mac, _)| *mac).collect();
    let mut stuck = StuckClosing::default();
    let mut stuck_reported = false;
    let mut next_stuck_attempt = Instant::now();
    let mut stuck_cleared_at: Option<Instant> = None;
    let mut stuck_returns: u32 = 0;
    let mut tick = interval(CHECK_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut tracker = StallTracker::default();
    let mut deaf = DeafTracker::default();
    let mut discovery = DiscoveryTracker::default();
    let mut next_attempt = Instant::now();
    let mut next_deaf_attempt = Instant::now();
    let mut next_discovery_attempt = Instant::now();
    // When a stuck discovery was last cleared, and how many times in a row it
    // has come back soon after (see `reflap_hold`).
    let mut discovery_cleared_at: Option<Instant> = None;
    let mut quick_returns: u32 = 0;
    let mut unreadable = false;
    // Counts the controller's advertising reports from here on; stops when this
    // future is dropped (the bridge run ends).
    let reports = platform::AdvReports::listen(adapter.clone(), index, heard.clone());
    loop {
        tick.tick().await;
        let counters = match platform::counters(index) {
            Ok(Some(counters)) => {
                if unreadable {
                    unreadable = false;
                    info!(adapter = %adapter, "the adapter's packet counters can be read again; the controller stall check is back on");
                }
                Some(counters)
            }
            // The adapter has gone. The stack watchdog's presence check handles
            // that; this check has nothing to judge until it is back.
            Ok(None) => {
                debug!(adapter = %adapter, "the adapter is not there to read its packet counters");
                None
            }
            Err(e) => {
                if !unreadable {
                    unreadable = true;
                    warn!(
                        adapter = %adapter, error = %e,
                        "cannot read the adapter's packet counters — a stalled Bluetooth \
                         controller will not be noticed until this clears"
                    );
                }
                None
            }
        };
        let Some(counters) = counters else {
            tracker.forget();
            deaf.forget();
            discovery.forget();
            health.stalled.store(false, Ordering::Relaxed);
            health.discovery_stuck.store(false, Ordering::Relaxed);
            continue;
        };
        let now = Instant::now();
        let sample = Sample { counters, writes: ble::writes_accepted(), sessions: scan.connected() };
        let starts = ble::discovery_starts();
        trace!(
            adapter = %adapter, acl_tx = counters.acl_tx, acl_rx = counters.acl_rx,
            cmd_tx = counters.cmd_tx, inquiry = counters.inquiry, discovery_starts = starts,
            writes = sample.writes, sessions = sample.sessions,
            adv_reports = reports.count(), "controller counters"
        );
        match tracker.observe(sample, now, STALL_AFTER) {
            Edge::Steady => {}
            Edge::Stalled { quiet_for, writes } => {
                error!(
                    adapter = %adapter, quiet_secs = quiet_for.as_secs(), writes,
                    lights_reported_connected = sample.sessions,
                    "the Bluetooth controller has stopped passing traffic: writes are being \
                     accepted but no packet is leaving the adapter, so no light is being reached \
                     even though the platform still reports them connected"
                );
            }
            Edge::Moving { after } => info!(
                adapter = %adapter, after_secs = after.as_secs(),
                "the Bluetooth controller is passing traffic again (data is coming back from the lights)"
            ),
        }
        // Without a working listener the count never moves, which would read as
        // deafness; `listening` is false until the socket is open and verified.
        if reports.listening() {
            match deaf.observe(reports.count(), sample.sessions, now, DEAF_AFTER) {
                DeafEdge::Steady => {}
                DeafEdge::Deaf { silent_for } => error!(
                    adapter = %adapter, silent_secs = silent_for.as_secs(),
                    "the Bluetooth controller has stopped hearing: no advertisement from any \
                     device has reached it while no light is connected, so no light can be \
                     found or reconnected"
                ),
                DeafEdge::Hearing { after } => info!(
                    adapter = %adapter, after_secs = after.as_secs(),
                    "the Bluetooth controller is hearing advertisements again"
                ),
            }
        } else {
            deaf.forget();
        }
        match discovery.observe(counters.cmd_tx, starts, now, DISCOVERY_STUCK_AFTER) {
            DiscoveryEdge::Steady => {}
            DiscoveryEdge::Stuck { quiet_for, starts: unanswered } => {
                error!(
                    adapter = %adapter, quiet_secs = quiet_for.as_secs(), scans = unanswered,
                    lights_connected = sample.sessions, missing = scan.searching(),
                    inquiry_marked_running = counters.inquiry,
                    "Bluetooth discovery is stuck: scans are being accepted but not one command has \
                     reached the controller, so no light that is missing can be found or reconnect \
                     (the connected ones are unaffected)"
                );
                // Back soon after the last reset: hold the next one off longer.
                match discovery_cleared_at {
                    Some(at) if now.saturating_duration_since(at) < DISCOVERY_REFLAP_WINDOW => {
                        quick_returns = quick_returns.saturating_add(1);
                        let hold = reflap_hold(quick_returns);
                        next_discovery_attempt = next_discovery_attempt.max(at + hold);
                        warn!(
                            adapter = %adapter, times = quick_returns, hold_secs = hold.as_secs(),
                            "discovery got stuck again soon after the last reset; waiting longer before the next one"
                        );
                    }
                    _ => quick_returns = 0,
                }
            }
            DiscoveryEdge::Moving { after } => info!(
                adapter = %adapter, after_secs = after.as_secs(),
                "Bluetooth discovery is reaching the controller again"
            ),
        }
        health.stalled.store(tracker.stalled() || deaf.deaf(), Ordering::Relaxed);
        health.discovery_stuck.store(discovery.stuck(), Ordering::Relaxed);

        if tracker.stalled() && now >= next_attempt {
            // Still bad = no data has come back from any light since this reading.
            let outcome = recovery
                .recover(Problem::ControllerStalled, "controller", |_| async move {
                    !matches!(platform::counters(index), Ok(Some(c)) if c.acl_rx != counters.acl_rx)
                })
                .await;
            let now = Instant::now();
            match outcome {
                Outcome::AlreadyClear => {
                    info!(adapter = %adapter, "the Bluetooth controller started passing traffic again before recovery ran");
                    tracker.forget();
                }
                Outcome::Cleared(step) => {
                    info!(adapter = %adapter, step = %step, "the Bluetooth controller is passing traffic again");
                    tracker.forget();
                }
                Outcome::StillStale => {
                    next_attempt = now + RETRY_AFTER;
                    error!(
                        adapter = %adapter, retry_secs = RETRY_AFTER.as_secs(),
                        "no data has come back from any light after every permitted recovery step \
                         (the controller is still stalled, or no light is in reach) — check `dmesg`; \
                         replugging the adapter may be the only fix"
                    );
                }
                Outcome::RateLimited => {
                    next_attempt = now + RATE_LIMITED_RETRY;
                    debug!(adapter = %adapter, "controller stall recovery is rate-limited; will ask again");
                }
                Outcome::Disabled => {
                    next_attempt = now + RETRY_AFTER;
                    warn!(
                        adapter = %adapter,
                        "the Bluetooth controller is stalled, and stale_link_recovery = \"off\" — not \
                         touching the adapter; no light is being reached until it is reset by hand \
                         (`btmgmt power off`, `btmgmt power on`, `systemctl restart bluetooth`)"
                    );
                }
            }
        }

        let now = Instant::now();
        if deaf.deaf() && now >= next_deaf_attempt {
            // Still bad = nothing heard since this decision, and no light back.
            let heard_before = reports.count();
            let (r, s) = (&reports, &scan);
            let outcome = recovery
                .recover(Problem::ControllerDeaf, "controller", move |_| async move {
                    r.count() == heard_before && s.connected() == 0
                })
                .await;
            let now = Instant::now();
            match outcome {
                Outcome::AlreadyClear => {
                    info!(adapter = %adapter, "the Bluetooth controller heard again before recovery ran");
                    deaf.forget();
                }
                Outcome::Cleared(step) => {
                    info!(adapter = %adapter, step = %step, "the Bluetooth controller is hearing again");
                    deaf.forget();
                }
                Outcome::StillStale => {
                    next_deaf_attempt = now + DEAF_RETRY_AFTER;
                    error!(
                        adapter = %adapter, retry_secs = DEAF_RETRY_AFTER.as_secs(),
                        "the controller still hears nothing after every permitted recovery step \
                         (it is still deaf, or every light is off and nothing else is transmitting) \
                         — check `dmesg`; replugging the adapter may be the only fix"
                    );
                }
                Outcome::RateLimited => {
                    next_deaf_attempt = now + RATE_LIMITED_RETRY;
                    debug!(adapter = %adapter, "deaf controller recovery is rate-limited; will ask again");
                }
                Outcome::Disabled => {
                    next_deaf_attempt = now + DEAF_RETRY_AFTER;
                    warn!(
                        adapter = %adapter,
                        "the Bluetooth controller hears nothing, and stale_link_recovery = \"off\" — \
                         not touching the adapter; no light can reconnect until it is reset by hand \
                         (`btmgmt power off`, `btmgmt power on`, `systemctl restart bluetooth`)"
                    );
                }
            }
        }

        let now = Instant::now();
        if discovery.stuck() && now >= next_discovery_attempt {
            let judge = std::sync::Mutex::new(DiscoveryJudge::new(DiscoveryReading {
                cmd_tx: counters.cmd_tx,
                starts,
                sessions: sample.sessions,
            }));
            let (j, s) = (&judge, &scan);
            let outcome = recovery
                .recover(Problem::DiscoveryStuck, "controller", move |check| async move {
                    let reading = match platform::counters(index) {
                        Ok(Some(c)) => DiscoveryReading {
                            cmd_tx: c.cmd_tx,
                            starts: ble::discovery_starts(),
                            sessions: s.connected(),
                        },
                        // Unreadable or gone: nothing proves it cleared.
                        _ => return true,
                    };
                    j.lock().unwrap_or_else(|p| p.into_inner()).still_stuck(check, reading)
                })
                .await;
            let now = Instant::now();
            match outcome {
                Outcome::AlreadyClear => {
                    info!(adapter = %adapter, "Bluetooth discovery reached the controller again before recovery ran");
                    discovery.forget();
                    discovery_cleared_at = Some(now);
                }
                Outcome::Cleared(step) => {
                    info!(adapter = %adapter, step = %step, "Bluetooth discovery is working again");
                    discovery.forget();
                    discovery_cleared_at = Some(now);
                }
                Outcome::StillStale => {
                    next_discovery_attempt = now + DISCOVERY_RETRY_AFTER;
                    error!(
                        adapter = %adapter, retry_secs = DISCOVERY_RETRY_AFTER.as_secs(),
                        "Bluetooth discovery is still stuck after every permitted recovery step — \
                         missing lights cannot reconnect; check `dmesg`, and replug the adapter if \
                         this persists"
                    );
                }
                Outcome::RateLimited => {
                    next_discovery_attempt = now + RATE_LIMITED_RETRY;
                    debug!(adapter = %adapter, "stuck discovery recovery is rate-limited; will ask again");
                }
                Outcome::Disabled => {
                    next_discovery_attempt = now + DISCOVERY_RETRY_AFTER;
                    warn!(
                        adapter = %adapter,
                        "Bluetooth discovery is stuck, and stale_link_recovery = \"off\" — not touching \
                         the adapter; missing lights cannot reconnect until it is reset by hand \
                         (`btmgmt power off`, `btmgmt power on`)"
                    );
                }
            }
        }

        // A light's connection the kernel is stuck closing: no reconnect to
        // that light can complete until the adapter is reset. Only for a light
        // heard advertising since (it is there to come back; a light switched
        // off never costs the others a reset).
        let now = Instant::now();
        if let Some((at, conns)) = links.list(now) {
            stuck.observe(at, &conns, &watched);
        }
        let stuck_now: Vec<([u8; 6], Instant)> = stuck
            .stuck(STUCK_CLOSING_AFTER)
            .into_iter()
            .filter(|(mac, since)| heard.last(*mac).is_some_and(|h| h >= *since))
            .collect();
        if stuck_now.is_empty() {
            stuck_reported = false;
        } else {
            if !stuck_reported {
                stuck_reported = true;
                let names: Vec<&str> = stuck_now
                    .iter()
                    .filter_map(|(mac, _)| lights.iter().find(|(m, _)| m == mac).map(|(_, l)| l.as_str()))
                    .collect();
                let stuck_secs = stuck_now.iter().map(|(_, s)| now.saturating_duration_since(*s).as_secs()).max();
                error!(
                    adapter = %adapter, lights = ?names, stuck_secs,
                    "the kernel has been stuck closing the connection to a light that is advertising \
                     again: no reconnect to it can complete until the adapter is reset"
                );
                // Back soon after the last reset: hold the next one off longer.
                match stuck_cleared_at {
                    Some(at) if now.saturating_duration_since(at) < DISCOVERY_REFLAP_WINDOW => {
                        stuck_returns = stuck_returns.saturating_add(1);
                        let hold = reflap_hold(stuck_returns);
                        next_stuck_attempt = next_stuck_attempt.max(at + hold);
                        warn!(
                            adapter = %adapter, times = stuck_returns, hold_secs = hold.as_secs(),
                            "a connection got stuck closing again soon after the last reset; waiting longer before the next one"
                        );
                    }
                    _ => stuck_returns = 0,
                }
            }
            if now >= next_stuck_attempt {
                // Still bad = a reading taken after the check began still
                // holds a configured light's connection stuck closing. A
                // reading that cannot be had proves nothing either way, and a
                // reset needs proof.
                let (l, w) = (&links, &watched);
                let outcome = recovery
                    .recover(Problem::KernelStuck, "controller", move |_| async move {
                        match l.fresh_list(Instant::now()).await {
                            Some(conns) => w.iter().any(|&mac| stuck_closing(&conns, mac)),
                            None => false,
                        }
                    })
                    .await;
                let now = Instant::now();
                match outcome {
                    Outcome::AlreadyClear | Outcome::Cleared(_) => {
                        match outcome {
                            Outcome::Cleared(step) => {
                                info!(adapter = %adapter, step = %step, "the kernel no longer holds any light's connection stuck closing")
                            }
                            _ => info!(adapter = %adapter, "the stuck connection cleared before recovery ran"),
                        }
                        stuck.forget();
                        stuck_reported = false;
                        stuck_cleared_at = Some(now);
                    }
                    Outcome::StillStale => {
                        next_stuck_attempt = now + STUCK_RETRY_AFTER;
                        error!(
                            adapter = %adapter, retry_secs = STUCK_RETRY_AFTER.as_secs(),
                            "the kernel still holds a light's connection stuck closing after every \
                             permitted recovery step — check `dmesg`; replugging the adapter may be the only fix"
                        );
                    }
                    Outcome::RateLimited => {
                        next_stuck_attempt = now + RATE_LIMITED_RETRY;
                        debug!(adapter = %adapter, "stuck connection recovery is rate-limited; will ask again");
                    }
                    Outcome::Disabled => {
                        next_stuck_attempt = now + STUCK_RETRY_AFTER;
                        warn!(
                            adapter = %adapter,
                            "the kernel holds a light's connection stuck closing, and stale_link_recovery = \
                             \"off\" — not touching the adapter; that light cannot reconnect until it is \
                             reset by hand (`btmgmt power off`, `btmgmt power on`)"
                        );
                    }
                }
            }
        }
        health.stalled.store(tracker.stalled() || deaf.deaf(), Ordering::Relaxed);
        health.discovery_stuck.store(discovery.stuck(), Ordering::Relaxed);
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::io;
    use std::mem::size_of;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::io::unix::AsyncFd;
    use tokio::task::JoinHandle;
    use tracing::{debug, info, warn};

    use super::Counters;

    /// `BTPROTO_HCI`, from the kernel's `include/net/bluetooth/bluetooth.h`.
    const BTPROTO_HCI: libc::c_int = 1;
    /// `_IOR('H', 211, int)`, from `include/net/bluetooth/hci_sock.h`.
    const HCIGETDEVINFO: libc::c_ulong = 0x8004_48D3;

    /// `struct hci_dev_stats` in `include/net/bluetooth/hci_sock.h`.
    #[repr(C)]
    #[derive(Debug, Default)]
    pub(super) struct DevStats {
        pub err_rx: u32,
        pub err_tx: u32,
        pub cmd_tx: u32,
        pub evt_rx: u32,
        pub acl_tx: u32,
        pub acl_rx: u32,
        pub sco_tx: u32,
        pub sco_rx: u32,
        pub byte_rx: u32,
        pub byte_tx: u32,
    }

    /// `struct hci_dev_info` in `include/net/bluetooth/hci_sock.h`.
    #[repr(C)]
    #[derive(Debug, Default)]
    pub(super) struct DevInfo {
        pub dev_id: u16,
        pub name: [u8; 8],
        pub bdaddr: [u8; 6],
        pub flags: u32,
        pub dev_type: u8,
        pub features: [u8; 8],
        pub pkt_type: u32,
        pub link_policy: u32,
        pub link_mode: u32,
        pub acl_mtu: u16,
        pub acl_pkts: u16,
        pub sco_mtu: u16,
        pub sco_pkts: u16,
        pub stat: DevStats,
    }

    /// `HCI_INQUIRY`, the bit of `hci_dev_info.flags` that `hciconfig` prints as
    /// `INQUIRY` (`include/net/bluetooth/hci.h`: UP, INIT, RUNNING, PSCAN, ISCAN,
    /// AUTH, ENCRYPT, INQUIRY).
    pub(super) const HCI_INQUIRY: u32 = 7;

    /// Read adapter `index`'s packet counters. `Ok(None)` = no such adapter. The
    /// kernel answers from memory without talking to the controller, so this
    /// returns at once even with the controller stalled, and needs no privilege.
    pub fn counters(index: u16) -> io::Result<Option<Counters>> {
        // SAFETY: plain socket(2) with constant arguments; the result is checked.
        let fd = unsafe {
            libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI)
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created, checked, and is owned by nothing else.
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut info = DevInfo { dev_id: index, ..DevInfo::default() };
        // SAFETY: `info` is a live, exclusively borrowed `struct hci_dev_info`
        // (its layout is pinned by a test), which is what HCIGETDEVINFO fills.
        let rc = unsafe { libc::ioctl(sock.as_raw_fd(), HCIGETDEVINFO, &mut info as *mut DevInfo) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENODEV) { Ok(None) } else { Err(e) };
        }
        Ok(Some(Counters {
            acl_tx: info.stat.acl_tx,
            acl_rx: info.stat.acl_rx,
            cmd_tx: info.stat.cmd_tx,
            inquiry: info.flags & (1 << HCI_INQUIRY) != 0,
        }))
    }

    /// `_IOR('H', 212, int)`, from `include/net/bluetooth/hci_sock.h`.
    pub(super) const HCIGETCONNLIST: libc::c_ulong = 0x8004_48D4;
    /// How many connections one read asks for. The kernel takes up to two
    /// pages' worth; a bridge has a handful.
    pub(super) const MAX_CONNS: usize = 32;

    /// `struct hci_conn_info` in `include/net/bluetooth/hci_sock.h`.
    #[repr(C)]
    #[derive(Debug, Default, Clone, Copy)]
    pub(super) struct ConnInfo {
        pub handle: u16,
        /// Least significant byte first, as the controller sends it.
        pub bdaddr: [u8; 6],
        pub link_type: u8,
        pub out: u8,
        pub state: u16,
        pub link_mode: u32,
    }

    /// `struct hci_conn_list_req`, with room for [`MAX_CONNS`] entries.
    #[repr(C)]
    pub(super) struct ConnListReq {
        pub dev_id: u16,
        pub conn_num: u16,
        pub conn_info: [ConnInfo; MAX_CONNS],
    }

    /// One entry in the form the rest of the bridge uses. Pure.
    pub(super) fn kernel_conn(c: &ConnInfo) -> super::KernelConn {
        let mut addr = c.bdaddr;
        addr.reverse();
        super::KernelConn { addr, handle: c.handle, state: c.state }
    }

    /// Adapter `index`'s connection list, as `hcitool con` prints it. `Ok(None)`
    /// = no such adapter. Answered from the kernel's memory without talking to
    /// the controller, and needs no privilege.
    pub fn connections(index: u16) -> io::Result<Option<Vec<super::KernelConn>>> {
        // SAFETY: plain socket(2) with constant arguments; the result is checked.
        let fd = unsafe {
            libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI)
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created, checked, and is owned by nothing else.
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut req = ConnListReq {
            dev_id: index,
            conn_num: MAX_CONNS as u16,
            conn_info: [ConnInfo::default(); MAX_CONNS],
        };
        // SAFETY: `req` is a live, exclusively borrowed `struct hci_conn_list_req`
        // with room for `conn_num` entries (its layout is pinned by a test),
        // which is what HCIGETCONNLIST reads and fills.
        let rc = unsafe { libc::ioctl(sock.as_raw_fd(), HCIGETCONNLIST, &mut req as *mut ConnListReq) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENODEV) { Ok(None) } else { Err(e) };
        }
        let n = usize::from(req.conn_num).min(MAX_CONNS);
        Ok(Some(req.conn_info[..n].iter().map(kernel_conn).collect()))
    }

    /// `SOL_HCI` and `HCI_FILTER`, from `include/net/bluetooth/hci_sock.h`.
    const SOL_HCI: libc::c_int = 0;
    const HCI_FILTER: libc::c_int = 2;
    /// `HCI_CHANNEL_RAW`: the channel hcidump reads; it sees every event the
    /// controller sends, and listening on it asks nothing of the controller.
    const HCI_CHANNEL_RAW: u16 = 0;
    /// How soon to try again after the socket could not be opened or closed.
    const REOPEN_AFTER: Duration = Duration::from_secs(5);

    /// `struct sockaddr_hci`.
    #[repr(C)]
    pub(super) struct SockAddrHci {
        pub family: libc::sa_family_t,
        pub dev: u16,
        pub channel: u16,
    }

    /// `struct hci_ufilter`, the user-space form `HCI_FILTER` takes and gives.
    #[repr(C)]
    #[derive(Debug, Default)]
    pub(super) struct HciFilter {
        pub type_mask: u32,
        pub event_mask: [u32; 2],
        pub opcode: u16,
    }

    /// Events only, and of those only LE Meta.
    pub(super) fn le_meta_filter() -> HciFilter {
        let ev = super::EVT_LE_META as u32;
        let mut event_mask = [0u32; 2];
        event_mask[(ev >> 5) as usize] = 1 << (ev & 31);
        HciFilter { type_mask: 1 << super::HCI_EVENT_PKT, event_mask, opcode: 0 }
    }

    /// Whether `f` still lets LE Meta events through. The kernel silently masks
    /// a filter down to a "safe" set for a socket opened without CAP_NET_RAW,
    /// and LE Meta is not in that set: such a socket would read nothing, and a
    /// working controller would look deaf.
    pub(super) fn passes_le_meta(f: &HciFilter) -> bool {
        let want = le_meta_filter();
        f.type_mask & want.type_mask != 0 && f.event_mask[1] & want.event_mask[1] != 0
    }

    /// `HCI_DEV_NONE`: bound to this, a raw socket hears EVERY adapter.
    const HCI_DEV_NONE: u16 = 0xFFFF;

    fn open(index: u16) -> io::Result<OwnedFd> {
        if index == HCI_DEV_NONE {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        // SAFETY: plain socket(2) with constant arguments; the result is checked.
        let fd = unsafe {
            libc::socket(
                libc::AF_BLUETOOTH,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                BTPROTO_HCI,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created, checked, and is owned by nothing else.
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        let addr = SockAddrHci {
            family: libc::AF_BLUETOOTH as libc::sa_family_t,
            dev: index,
            channel: HCI_CHANNEL_RAW,
        };
        // SAFETY: `addr` is a live `struct sockaddr_hci` and the length is its size.
        let rc = unsafe {
            libc::bind(
                sock.as_raw_fd(),
                &addr as *const SockAddrHci as *const libc::sockaddr,
                size_of::<SockAddrHci>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let want = le_meta_filter();
        // SAFETY: `want` is a live `struct hci_ufilter` and the length is its size.
        let rc = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                SOL_HCI,
                HCI_FILTER,
                &want as *const HciFilter as *const libc::c_void,
                size_of::<HciFilter>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut got = HciFilter::default();
        let mut len = size_of::<HciFilter>() as libc::socklen_t;
        // SAFETY: `got` is a live, exclusively borrowed `struct hci_ufilter` and
        // `len` holds its size, which is what HCI_FILTER fills.
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                SOL_HCI,
                HCI_FILTER,
                &mut got as *mut HciFilter as *mut libc::c_void,
                &mut len,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if !passes_le_meta(&got) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the kernel filtered LE events out of the raw HCI socket (the process lacks CAP_NET_RAW)",
            ));
        }
        Ok(sock)
    }

    /// Counts the controller's advertising reports in a task of its own, which
    /// ends when this is dropped.
    pub struct AdvReports {
        count: Arc<AtomicU64>,
        listening: Arc<AtomicBool>,
        task: JoinHandle<()>,
    }

    impl AdvReports {
        /// Also notes, in `heard`, every configured light it hears.
        pub fn listen(adapter: String, index: u16, heard: Arc<super::Heard>) -> Self {
            let count = Arc::new(AtomicU64::new(0));
            let listening = Arc::new(AtomicBool::new(false));
            let task = tokio::spawn(run(adapter, index, count.clone(), listening.clone(), heard));
            Self { count, listening, task }
        }

        /// Reports seen so far. Only ever compare it for equality.
        pub fn count(&self) -> u64 {
            self.count.load(Ordering::Relaxed)
        }

        /// Whether the socket is open and verified to pass advertising reports.
        pub fn listening(&self) -> bool {
            self.listening.load(Ordering::Relaxed)
        }
    }

    impl Drop for AdvReports {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn run(
        adapter: String,
        index: u16,
        count: Arc<AtomicU64>,
        listening: Arc<AtomicBool>,
        heard: Arc<super::Heard>,
    ) {
        let mut complained = false;
        loop {
            match open(index).and_then(AsyncFd::new) {
                Ok(fd) => {
                    if complained {
                        complained = false;
                        info!(adapter = %adapter, "counting the controller's advertising reports again; the deaf controller check is back on");
                    }
                    listening.store(true, Ordering::Relaxed);
                    let e = read_reports(&fd, &count, &heard).await;
                    listening.store(false, Ordering::Relaxed);
                    debug!(adapter = %adapter, error = %e, "the advertising report socket closed; reopening");
                }
                // The adapter has gone; the presence check deals with that.
                Err(e) if e.raw_os_error() == Some(libc::ENODEV) => {
                    debug!(adapter = %adapter, "the adapter is not there to count its advertising reports");
                }
                Err(e) => {
                    if !complained {
                        complained = true;
                        warn!(
                            adapter = %adapter, error = %e,
                            "cannot count the controller's advertising reports — a Bluetooth \
                             controller that stops hearing will not be noticed until this clears"
                        );
                    }
                }
            }
            tokio::time::sleep(REOPEN_AFTER).await;
        }
    }

    /// Count reports until the socket fails; returns why it did.
    async fn read_reports(fd: &AsyncFd<OwnedFd>, count: &AtomicU64, heard: &super::Heard) -> io::Error {
        // An HCI event is at most 2 + 255 bytes after its type byte.
        let mut buf = [0u8; 260];
        loop {
            let mut guard = match fd.readable().await {
                Ok(guard) => guard,
                Err(e) => return e,
            };
            let read = guard.try_io(|inner| {
                // SAFETY: `buf` is a live, exclusively borrowed buffer of the length given.
                let n = unsafe { libc::read(inner.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match read {
                Ok(Ok(0)) => return io::Error::new(io::ErrorKind::UnexpectedEof, "the kernel closed the socket"),
                Ok(Ok(n)) => {
                    if super::is_adv_report(&buf[..n]) {
                        count.fetch_add(1, Ordering::Relaxed);
                        heard.note(&buf[..n], std::time::Instant::now());
                    }
                }
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(e)) => return e,
                // Not ready after all; wait for the next readiness.
                Err(_would_block) => {}
            }
        }
    }

    #[cfg(test)]
    pub(super) fn open_for_test(index: u16) -> io::Result<OwnedFd> {
        open(index)
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use std::io;

    use super::Counters;

    pub fn counters(_index: u16) -> io::Result<Option<Counters>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "HCI counters exist only on Linux"))
    }

    pub fn connections(_index: u16) -> io::Result<Option<Vec<super::KernelConn>>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "the kernel connection list exists only on Linux"))
    }

    /// There is no raw HCI socket to read: never listening, so never deaf.
    pub struct AdvReports;

    impl AdvReports {
        pub fn listen(_adapter: String, _index: u16, _heard: std::sync::Arc<super::Heard>) -> Self {
            Self
        }

        pub fn count(&self) -> u64 {
            0
        }

        pub fn listening(&self) -> bool {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = STALL_AFTER;

    fn sample(acl_tx: u32, acl_rx: u32, writes: u64, sessions: usize) -> Sample {
        Sample { counters: Counters { acl_tx, acl_rx, cmd_tx: 0, inquiry: false }, writes, sessions }
    }

    #[test]
    fn hci_index_is_the_number_in_a_bluez_adapter_id() {
        assert_eq!(hci_index("hci0"), Some(0));
        assert_eq!(hci_index("hci12"), Some(12));
        for bad in ["", "hci", "hci-1", "bt0", "hci0 (usb:v1D6B)", "WinRT"] {
            assert_eq!(hci_index(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_healthy_fleet_never_stalls_however_long_it_runs() {
        // Measured shape: every probe tick the lights get status queries and the
        // packet counter moves with them.
        let t0 = Instant::now();
        let mut t = StallTracker::default();
        let (mut tx, mut writes) = (100u32, 0u64);
        for tick in 0..2_000u64 {
            if tick % 4 == 0 {
                writes += 8;
                tx += 8;
            }
            let edge = t.observe(sample(tx, 50, writes, 4), t0 + Duration::from_secs(tick * 5), LIMIT);
            assert_eq!(edge, Edge::Steady, "tick {tick}");
        }
    }

    #[test]
    fn the_2026_11_03_stall_is_reported_at_the_limit_and_not_before() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut t = StallTracker::default();
        // Baseline, then one last sample where the counter moved.
        assert_eq!(t.observe(sample(12_148, 7_429, 100, 4), at(0), LIMIT), Edge::Steady);
        // From here the platform keeps accepting writes and nothing goes out.
        let mut writes = 100;
        for s in (5..95).step_by(5) {
            writes += 2;
            assert_eq!(t.observe(sample(12_148, 7_429, writes, 4), at(s), LIMIT), Edge::Steady, "at {s} s");
        }
        // The wait began at the first sample that saw an unsent write (5 s).
        writes += 2;
        assert_eq!(
            t.observe(sample(12_148, 7_429, writes, 4), at(95), LIMIT),
            Edge::Stalled { quiet_for: LIMIT, writes: writes - 100 }
        );
        assert!(t.stalled());
        // Reported once; it stays stalled while nothing moves.
        for s in (100..400).step_by(5) {
            writes += 2;
            assert_eq!(t.observe(sample(12_148, 7_429, writes, 4), at(s), LIMIT), Edge::Steady);
            assert!(t.stalled());
        }
    }

    #[test]
    fn an_idle_adapter_is_not_a_stalled_one() {
        // A flat counter with nothing asked of it, e.g. a long probe interval
        // over a static scene: no write, no verdict, ever.
        let t0 = Instant::now();
        let mut t = StallTracker::default();
        for s in (0..100_000u64).step_by(5) {
            assert_eq!(t.observe(sample(7, 7, 42, 4), t0 + Duration::from_secs(s), LIMIT), Edge::Steady);
        }
    }

    #[test]
    fn one_unsent_write_is_not_enough() {
        // The accepted count is read apart from the packet counter, and a write
        // can lose a race with its link going down. With a long probe interval
        // the next write may be minutes away; it decides, the clock alone doesn't.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut t = StallTracker::default();
        assert_eq!(t.observe(sample(7, 7, 10, 1), at(0), LIMIT), Edge::Steady);
        for s in (5..1_000).step_by(5) {
            assert_eq!(t.observe(sample(7, 7, 11, 1), at(s), LIMIT), Edge::Steady, "at {s} s");
        }
        // Next write, and its packet left: it was only ever the race.
        assert_eq!(t.observe(sample(8, 7, 12, 1), at(1_000), LIMIT), Edge::Steady);
        // The same thing again, except this write's packet never leaves.
        assert_eq!(t.observe(sample(8, 7, 13, 1), at(1_005), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(8, 7, 14, 1), at(1_100), LIMIT), Edge::Stalled {
            quiet_for: Duration::from_secs(95),
            writes: 2,
        });
    }

    #[test]
    fn a_packet_leaving_restarts_the_wait() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut t = StallTracker::default();
        assert_eq!(t.observe(sample(1, 0, 0, 1), at(0), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(1, 0, 2, 1), at(5), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(1, 0, 4, 1), at(90), LIMIT), Edge::Steady);
        // A packet got out at 91 s, so the earlier wait no longer counts.
        assert_eq!(t.observe(sample(2, 0, 4, 1), at(91), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(2, 0, 6, 1), at(96), LIMIT), Edge::Steady, "the wait starts again");
        assert_eq!(t.observe(sample(2, 0, 8, 1), at(185), LIMIT), Edge::Steady);
        assert!(matches!(t.observe(sample(2, 0, 10, 1), at(186), LIMIT), Edge::Stalled { .. }));
    }

    #[test]
    fn with_no_session_there_is_nothing_to_judge() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut t = StallTracker::default();
        assert_eq!(t.observe(sample(1, 1, 0, 1), at(0), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(1, 1, 2, 1), at(5), LIMIT), Edge::Steady);
        // The last light went away with its writes unsent, which is what a light
        // being switched off looks like. It must not read as a stall.
        assert_eq!(t.observe(sample(1, 1, 2, 0), at(10), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(1, 1, 2, 0), at(1_000), LIMIT), Edge::Steady);
        // A light coming back starts from nothing: the old writes don't count.
        assert_eq!(t.observe(sample(1, 1, 2, 1), at(1_005), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(1, 1, 2, 1), at(2_000), LIMIT), Edge::Steady);
    }

    #[test]
    fn only_data_from_a_light_ends_a_reported_stall() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        for (tx, rx) in [(10, 6), (11, 6), (0, 0)] {
            let mut t = StallTracker::default();
            assert_eq!(t.observe(sample(10, 5, 0, 1), at(0), LIMIT), Edge::Steady);
            assert_eq!(t.observe(sample(10, 5, 2, 1), at(5), LIMIT), Edge::Steady);
            assert!(matches!(t.observe(sample(10, 5, 4, 1), at(100), LIMIT), Edge::Stalled { .. }));
            assert_eq!(
                t.observe(sample(tx, rx, 4, 1), at(160), LIMIT),
                Edge::Moving { after: Duration::from_secs(60) },
                "tx {tx} rx {rx}: any change in received data counts, including a counter that went backwards"
            );
            assert!(!t.stalled());
        }
    }

    #[test]
    fn packets_going_out_do_not_end_a_reported_stall() {
        // Seen on the rig with the controller kept stalled through recovery: the
        // reset gives it fresh transmit credits, lights retrying their connections
        // spend them, and nothing ever comes back.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut t = StallTracker::default();
        assert_eq!(t.observe(sample(10, 5, 0, 4), at(0), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(10, 5, 2, 4), at(5), LIMIT), Edge::Steady);
        assert!(matches!(t.observe(sample(10, 5, 4, 4), at(100), LIMIT), Edge::Stalled { .. }));
        for (i, tx) in (11..40).enumerate() {
            assert_eq!(t.observe(sample(tx, 5, 4, 0), at(105 + i as u64 * 5), LIMIT), Edge::Steady);
            assert!(t.stalled());
        }
    }

    #[test]
    fn a_stall_stays_reported_while_the_recovery_has_dropped_every_light() {
        // The ladder's power-cycle takes the session count to zero. That says
        // nothing about the controller, so it must not read as recovery.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut t = StallTracker::default();
        assert_eq!(t.observe(sample(10, 5, 0, 4), at(0), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(10, 5, 2, 4), at(5), LIMIT), Edge::Steady);
        assert!(matches!(t.observe(sample(10, 5, 4, 4), at(100), LIMIT), Edge::Stalled { .. }));
        assert_eq!(t.observe(sample(10, 5, 4, 0), at(105), LIMIT), Edge::Steady);
        assert!(t.stalled());
        assert_eq!(t.observe(sample(10, 6, 4, 1), at(120), LIMIT), Edge::Moving { after: Duration::from_secs(20) });
    }

    #[test]
    fn forgetting_starts_over_from_a_new_baseline() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut t = StallTracker::default();
        assert_eq!(t.observe(sample(10, 5, 0, 1), at(0), LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(10, 5, 2, 1), at(5), LIMIT), Edge::Steady);
        assert!(matches!(t.observe(sample(10, 5, 4, 1), at(100), LIMIT), Edge::Stalled { .. }));
        t.forget();
        assert!(!t.stalled());
        // The first sample after forgetting is a baseline, whatever it says.
        assert_eq!(t.observe(sample(99, 99, 4, 1), at(105), LIMIT), Edge::Steady);
    }

    #[test]
    fn a_clock_running_backwards_saturates() {
        let t0 = Instant::now() + Duration::from_secs(1_000);
        let mut t = StallTracker::default();
        assert_eq!(t.observe(sample(1, 1, 0, 1), t0, LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(1, 1, 2, 1), t0, LIMIT), Edge::Steady);
        assert_eq!(t.observe(sample(1, 1, 4, 1), t0 - Duration::from_secs(500), LIMIT), Edge::Steady);
    }

    /// The ioctl fills whatever bytes we hand it, so a layout that drifted from
    /// the kernel's would report some other field as the packet count, silently.
    /// Offsets worked out from the kernel's struct, confirmed against `hciconfig`
    /// on a real adapter.
    #[cfg(target_os = "linux")]
    #[test]
    fn hci_dev_info_has_the_kernels_layout() {
        use platform::{DevInfo, DevStats};
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<DevInfo>(), 92);
        assert_eq!(offset_of!(DevInfo, flags), 16);
        assert_eq!(offset_of!(DevInfo, features), 21);
        assert_eq!(offset_of!(DevInfo, pkt_type), 32);
        assert_eq!(offset_of!(DevInfo, acl_mtu), 44);
        assert_eq!(offset_of!(DevInfo, stat), 52);
        assert_eq!(offset_of!(DevStats, cmd_tx), 8);
        assert_eq!(offset_of!(DevStats, acl_tx), 16);
        assert_eq!(offset_of!(DevStats, acl_rx), 20);
        assert_eq!(platform::HCI_INQUIRY, 7);
    }

    /// Same reasoning as the device-info layout: a drifted layout would read
    /// some other field as a connection's state, silently.
    #[cfg(target_os = "linux")]
    #[test]
    fn hci_conn_list_has_the_kernels_layout() {
        use platform::{ConnInfo, ConnListReq, MAX_CONNS};
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<ConnInfo>(), 16);
        assert_eq!(offset_of!(ConnInfo, handle), 0);
        assert_eq!(offset_of!(ConnInfo, bdaddr), 2);
        assert_eq!(offset_of!(ConnInfo, link_type), 8);
        assert_eq!(offset_of!(ConnInfo, out), 9);
        assert_eq!(offset_of!(ConnInfo, state), 10);
        assert_eq!(offset_of!(ConnInfo, link_mode), 12);
        assert_eq!(offset_of!(ConnListReq, conn_num), 2);
        assert_eq!(offset_of!(ConnListReq, conn_info), 4);
        assert_eq!(size_of::<ConnListReq>(), 4 + 16 * MAX_CONNS);
        // _IOR('H', 212, int): the next ioctl after HCIGETDEVINFO (211).
        assert_eq!(platform::HCIGETCONNLIST, 0x8004_48D4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_connection_entry_comes_out_in_config_byte_order() {
        // `hcitool con` on .28, 2026-12-09: `< LE F2:43:CF:E2:23:D2 handle 19 state 8`.
        let info = platform::ConnInfo {
            handle: 19,
            bdaddr: [0xD2, 0x23, 0xE2, 0xCF, 0x43, 0xF2],
            link_type: 0x80,
            out: 1,
            state: 8,
            link_mode: 0,
        };
        assert_eq!(
            platform::kernel_conn(&info),
            KernelConn { addr: [0xF2, 0x43, 0xCF, 0xE2, 0x23, 0xD2], handle: 19, state: BT_DISCONN }
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_absent_adapter_has_no_connection_list() {
        match platform::connections(u16::MAX) {
            Ok(found) => assert_eq!(found, None),
            Err(e) => assert!(e.raw_os_error().is_some(), "{e}"),
        }
    }

    const TL97C: [u8; 6] = [0xF2, 0x43, 0xCF, 0xE2, 0x23, 0xD2];
    const TL120C: [u8; 6] = [0xD6, 0x50, 0xF2, 0xF6, 0xBB, 0x1B];

    fn conn(addr: [u8; 6], state: u16) -> KernelConn {
        KernelConn { addr, handle: 1, state }
    }

    #[test]
    fn only_a_connected_or_setting_up_link_counts_as_up() {
        assert_eq!(link_view(&[conn(TL97C, 1)], TL97C), LinkView::Up);
        assert_eq!(link_view(&[conn(TL97C, 7)], TL97C), LinkView::Up);
        for state in [2, 3, 4, 5, 6, 8, 9] {
            assert_eq!(link_view(&[conn(TL97C, state)], TL97C), LinkView::Down { state: Some(state) }, "state {state}");
        }
        // No connection at all: the 2026-09-12 case, reaped by the kernel.
        assert_eq!(link_view(&[], TL97C), LinkView::Down { state: None });
        // Somebody else's link says nothing about this light.
        assert_eq!(link_view(&[conn(TL120C, 1)], TL97C), LinkView::Down { state: None });
        // An old connection stuck closing next to a new one that works: up.
        assert_eq!(link_view(&[conn(TL97C, 8), conn(TL97C, 1)], TL97C), LinkView::Up);
        assert_eq!(link_view(&[conn(TL97C, 1), conn(TL97C, 8)], TL97C), LinkView::Up);
    }

    #[test]
    fn the_2026_12_09_connection_list_reads_as_two_lights_down() {
        // `hcitool con` on .28 at 13:00, eight hours after the stall.
        let list = [
            conn([0xFA, 0xF8, 0xA9, 0xB9, 0x41, 0x1C], 1),
            conn([0xCB, 0x33, 0x5A, 0xEE, 0x5A, 0x7C], 1),
            conn(TL97C, 8),
            conn(TL120C, 8),
        ];
        assert_eq!(link_view(&list, TL97C), LinkView::Down { state: Some(BT_DISCONN) });
        assert_eq!(link_view(&list, TL120C), LinkView::Down { state: Some(BT_DISCONN) });
        assert_eq!(link_view(&list, [0xCB, 0x33, 0x5A, 0xEE, 0x5A, 0x7C]), LinkView::Up);
    }

    #[test]
    fn an_old_or_missing_connection_list_says_nothing() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let max = LINKS_MAX_AGE;
        let held = (at(100), vec![conn(TL97C, 8)]);
        let read = |now, since| reading_of(Some(&held), TL97C, now, since, max);
        assert_eq!(read(at(100), at(0)), Some(LinkReading { at: at(100), view: LinkView::Down { state: Some(8) } }));
        assert!(read(at(100) + max, at(0)).is_some(), "at the limit");
        assert_eq!(read(at(101) + max, at(0)), None, "too old");
        // Taken before the session started: it describes an earlier link.
        assert_eq!(read(at(100), at(101)), None);
        assert!(read(at(100), at(100)).is_some());
        // Nothing read yet, or the list could not be read.
        assert_eq!(reading_of(None, TL97C, at(100), at(0), max), None);
        // A clock running backwards: saturates, never panics.
        assert!(read(at(50), at(0)).is_some());
        let links = KernelLinks::default();
        assert_eq!(links.latest(TL97C, at(1), at(0)), None);
        links.store(at(1), vec![conn(TL97C, 1)]);
        assert_eq!(links.latest(TL97C, at(1), at(0)).map(|r| r.view), Some(LinkView::Up));
        links.forget();
        assert_eq!(links.latest(TL97C, at(1), at(0)), None);
    }

    #[test]
    fn only_a_connection_at_bt_disconn_with_nothing_working_is_stuck_closing() {
        assert!(stuck_closing(&[conn(TL97C, BT_DISCONN)], TL97C));
        // A working connection next to it: the light is reachable.
        assert!(!stuck_closing(&[conn(TL97C, BT_DISCONN), conn(TL97C, 1)], TL97C));
        for state in [1, 2, 5, 6, 7, 9] {
            assert!(!stuck_closing(&[conn(TL97C, state)], TL97C), "state {state}");
        }
        assert!(!stuck_closing(&[], TL97C));
        assert!(!stuck_closing(&[conn(TL120C, BT_DISCONN)], TL97C), "somebody else's");
    }

    #[test]
    fn the_2026_12_09_stuck_connections_are_reported_at_the_limit_and_not_before() {
        // The proxy run: after the stall every light's connection sat at
        // state 8, BlueZ said disconnected, and no reconnect could complete.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let watched = [TL97C, TL120C];
        let mut s = StuckClosing::default();
        for t in (0..120).step_by(5) {
            s.observe(at(t), &[conn(TL97C, BT_DISCONN), conn(TL120C, BT_DISCONN)], &watched);
            assert!(s.stuck(STUCK_CLOSING_AFTER).is_empty(), "at {t} s");
        }
        s.observe(at(120), &[conn(TL97C, BT_DISCONN), conn(TL120C, BT_DISCONN)], &watched);
        let mut want = vec![(TL97C, at(0)), (TL120C, at(0))];
        want.sort();
        assert_eq!(s.stuck(STUCK_CLOSING_AFTER), want);
    }

    #[test]
    fn a_connection_closing_normally_is_never_stuck() {
        // Closed within the supervision timeout, again and again for ever.
        let t0 = Instant::now();
        let mut s = StuckClosing::default();
        for cycle in 0..2_000u64 {
            let base = t0 + Duration::from_secs(cycle * 60);
            s.observe(base, &[conn(TL97C, 1)], &[TL97C]);
            s.observe(base + Duration::from_secs(5), &[conn(TL97C, BT_DISCONN)], &[TL97C]);
            s.observe(base + Duration::from_secs(10), &[], &[TL97C]);
            assert!(s.stuck(STUCK_CLOSING_AFTER).is_empty());
        }
    }

    #[test]
    fn a_stuck_run_ends_with_anything_else_and_old_readings_count_once() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut s = StuckClosing::default();
        s.observe(at(0), &[conn(TL97C, BT_DISCONN)], &[TL97C]);
        s.observe(at(60), &[], &[TL97C]);
        s.observe(at(61), &[conn(TL97C, BT_DISCONN)], &[TL97C]);
        s.observe(at(180), &[conn(TL97C, BT_DISCONN)], &[TL97C]);
        assert!(s.stuck(STUCK_CLOSING_AFTER).is_empty(), "counted again from 61 s");
        // An older reading arriving late is ignored, whatever it says.
        s.observe(at(100), &[], &[TL97C]);
        s.observe(at(181), &[conn(TL97C, BT_DISCONN)], &[TL97C]);
        assert_eq!(s.stuck(STUCK_CLOSING_AFTER), vec![(TL97C, at(61))]);
        // A light that is not configured is never tracked.
        let mut s = StuckClosing::default();
        s.observe(at(0), &[conn(TL120C, BT_DISCONN)], &[TL97C]);
        s.observe(at(500), &[conn(TL120C, BT_DISCONN)], &[TL97C]);
        assert!(s.stuck(STUCK_CLOSING_AFTER).is_empty());
        // Forgetting starts over.
        let mut s = StuckClosing::default();
        s.observe(at(0), &[conn(TL97C, BT_DISCONN)], &[TL97C]);
        s.observe(at(200), &[conn(TL97C, BT_DISCONN)], &[TL97C]);
        assert_eq!(s.stuck(STUCK_CLOSING_AFTER).len(), 1);
        s.forget();
        assert!(s.stuck(Duration::ZERO).is_empty());
    }

    #[test]
    fn the_stuck_closing_limit_outlasts_any_legal_disconnect() {
        // 32 s is the longest supervision timeout the standard allows.
        const { assert!(STUCK_CLOSING_AFTER.as_secs() >= 3 * 32) };
        assert!(STUCK_CLOSING_AFTER < crate::light::LOST_RESET_AFTER);
        // A connection stuck again soon after a reset is held off like a
        // stuck discovery, so a fault that comes back cannot loop.
        assert!(reflap_hold(1) > STUCK_CLOSING_AFTER);
    }

    const STUCK: Duration = DISCOVERY_STUCK_AFTER;

    #[test]
    fn a_working_stack_with_lights_missing_never_reads_as_stuck() {
        // Measured shape after the 12-01 reset: a burst every ~23 s while a
        // light is missing, and every burst sends commands.
        let t0 = Instant::now();
        let mut d = DiscoveryTracker::default();
        let (mut cmd, mut starts) = (145_628u32, 0u64);
        for tick in 0..5_000u64 {
            if tick % 5 == 0 {
                starts += 1;
                cmd += 6;
            }
            let edge = d.observe(cmd, starts, t0 + Duration::from_secs(tick * 5), STUCK);
            assert_eq!(edge, DiscoveryEdge::Steady, "tick {tick}");
        }
    }

    #[test]
    fn an_idle_stack_is_not_a_stuck_one() {
        // Every light connected: no scan is asked for, no command is sent, for
        // as long as it lasts.
        let t0 = Instant::now();
        let mut d = DiscoveryTracker::default();
        for s in (0..200_000u64).step_by(5) {
            assert_eq!(d.observe(145_517, 9, t0 + Duration::from_secs(s), STUCK), DiscoveryEdge::Steady);
        }
    }

    #[test]
    fn the_2026_12_01_stuck_discovery_is_reported_at_the_limit_and_not_before() {
        // commands:145517 for 20 minutes while scans kept being accepted.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DiscoveryTracker::default();
        assert_eq!(d.observe(145_517, 100, at(0), STUCK), DiscoveryEdge::Steady);
        // The first unanswered start is seen at 5 s; that is when the wait begins.
        let mut starts = 100;
        for s in (5..185).step_by(5) {
            if s % 25 == 5 {
                starts += 1;
            }
            assert_eq!(d.observe(145_517, starts, at(s), STUCK), DiscoveryEdge::Steady, "at {s} s");
        }
        assert_eq!(
            d.observe(145_517, starts, at(185), STUCK),
            DiscoveryEdge::Stuck { quiet_for: STUCK, starts: starts - 100 }
        );
        assert!(d.stuck());
        // Reported once.
        for s in (190..2_000).step_by(5) {
            assert_eq!(d.observe(145_517, starts + s, at(s), STUCK), DiscoveryEdge::Steady);
            assert!(d.stuck());
        }
        // A command ends it.
        assert_eq!(d.observe(145_518, starts, at(2_000), STUCK), DiscoveryEdge::Moving { after: Duration::from_secs(1_815) });
        assert!(!d.stuck());
    }

    #[test]
    fn one_unanswered_scan_is_not_enough() {
        // However long ago: the count and the counter are read apart, so a
        // start can be counted a moment before its commands go out.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DiscoveryTracker::default();
        assert_eq!(d.observe(10, 5, at(0), STUCK), DiscoveryEdge::Steady);
        for s in (5..2_000).step_by(5) {
            assert_eq!(d.observe(10, 6, at(s), STUCK), DiscoveryEdge::Steady, "at {s} s");
        }
        assert_eq!(d.observe(10, 7, at(2_000), STUCK), DiscoveryEdge::Steady, "two are not enough either");
        assert!(matches!(d.observe(10, 8, at(2_005), STUCK), DiscoveryEdge::Stuck { .. }), "three are");
    }

    #[test]
    fn a_command_restarts_the_wait() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DiscoveryTracker::default();
        assert_eq!(d.observe(10, 0, at(0), STUCK), DiscoveryEdge::Steady);
        assert_eq!(d.observe(10, 3, at(5), STUCK), DiscoveryEdge::Steady);
        assert_eq!(d.observe(10, 9, at(180), STUCK), DiscoveryEdge::Steady);
        // One command went out at 181 s (a light's connection update, say).
        assert_eq!(d.observe(11, 9, at(181), STUCK), DiscoveryEdge::Steady);
        assert_eq!(d.observe(11, 10, at(186), STUCK), DiscoveryEdge::Steady, "the wait starts again");
        assert_eq!(d.observe(11, 14, at(365), STUCK), DiscoveryEdge::Steady);
        assert!(matches!(d.observe(11, 15, at(366), STUCK), DiscoveryEdge::Stuck { .. }));
    }

    #[test]
    fn forgetting_discovery_starts_from_a_new_baseline() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DiscoveryTracker::default();
        assert_eq!(d.observe(10, 0, at(0), STUCK), DiscoveryEdge::Steady);
        assert_eq!(d.observe(10, 1, at(5), STUCK), DiscoveryEdge::Steady);
        assert!(matches!(d.observe(10, 9, at(200), STUCK), DiscoveryEdge::Stuck { .. }));
        d.forget();
        assert!(!d.stuck());
        assert_eq!(d.observe(10, 9, at(205), STUCK), DiscoveryEdge::Steady, "a baseline, whatever it says");
        assert_eq!(d.observe(10, 9, at(5_000), STUCK), DiscoveryEdge::Steady, "no new scan, nothing to judge");
        // A clock that appears to run backwards saturates.
        assert_eq!(d.observe(10, 12, at(100), STUCK), DiscoveryEdge::Steady);
    }

    fn reading(cmd_tx: u32, starts: u64, sessions: usize) -> DiscoveryReading {
        DiscoveryReading { cmd_tx, starts, sessions }
    }

    #[test]
    fn a_power_cycles_own_commands_do_not_clear_a_stuck_discovery() {
        let step = crate::recovery::Step::CycleAdapter;
        let mut j = DiscoveryJudge::new(reading(145_517, 400, 2));
        // Nothing moved since the decision: still stuck, so the step runs.
        assert!(j.still_stuck(Check::Before, reading(145_517, 401, 2)));
        // The cycle sent 49 commands and its lights dropped: a baseline only.
        assert!(j.still_stuck(Check::After { step, first: true }, reading(145_566, 401, 0)));
        // Scans keep being accepted and nothing goes out: still stuck.
        assert!(j.still_stuck(Check::After { step, first: false }, reading(145_566, 403, 1)));
        assert!(j.still_stuck(Check::After { step, first: false }, reading(145_566, 405, 2)));
        // A scan accepted after the baseline, and commands with it: cleared.
        assert!(!j.still_stuck(Check::After { step, first: false }, reading(145_571, 406, 2)));
    }

    #[test]
    fn commands_without_a_scan_after_the_step_prove_nothing() {
        let step = crate::recovery::Step::CycleAdapter;
        let mut j = DiscoveryJudge::new(reading(10, 4, 2));
        assert!(j.still_stuck(Check::After { step, first: true }, reading(60, 4, 0)));
        assert!(j.still_stuck(Check::After { step, first: false }, reading(75, 4, 2)), "bluetoothd chatter after power-on");
        assert!(!j.still_stuck(Check::After { step, first: false }, reading(80, 5, 2)));
    }

    #[test]
    fn a_missing_light_coming_back_clears_a_stuck_discovery() {
        // With every light back nothing needs a scan, so nothing else could
        // ever prove it.
        let step = crate::recovery::Step::CycleAdapter;
        let mut j = DiscoveryJudge::new(reading(10, 4, 2));
        assert!(j.still_stuck(Check::After { step, first: true }, reading(60, 4, 2)));
        assert!(!j.still_stuck(Check::After { step, first: false }, reading(60, 4, 3)));
        // Before anything ran, too: nothing to do.
        let mut j = DiscoveryJudge::new(reading(10, 4, 2));
        assert!(!j.still_stuck(Check::Before, reading(10, 4, 3)));
        // And a command since the decision means it already cleared.
        let mut j = DiscoveryJudge::new(reading(10, 4, 2));
        assert!(!j.still_stuck(Check::Before, reading(11, 4, 2)));
    }

    #[test]
    fn the_baseline_is_taken_again_after_every_step() {
        // The daemon restart after a cycle that did not help sends its own
        // commands; they must not count against the cycle's baseline.
        let cycle = crate::recovery::Step::CycleAdapter;
        let restart = crate::recovery::Step::RestartDaemon;
        let mut j = DiscoveryJudge::new(reading(10, 4, 2));
        assert!(j.still_stuck(Check::After { step: cycle, first: true }, reading(60, 4, 0)));
        assert!(j.still_stuck(Check::After { step: cycle, first: false }, reading(60, 9, 2)));
        assert!(j.still_stuck(Check::After { step: restart, first: true }, reading(110, 10, 0)));
        assert!(j.still_stuck(Check::After { step: restart, first: false }, reading(110, 12, 1)));
        assert!(!j.still_stuck(Check::After { step: restart, first: false }, reading(115, 13, 1)));
    }

    #[test]
    fn a_discovery_that_keeps_coming_back_is_reset_less_and_less_often() {
        assert_eq!(reflap_hold(0), Duration::ZERO);
        assert_eq!(reflap_hold(1), DISCOVERY_REFLAP_MIN);
        assert_eq!(reflap_hold(2), DISCOVERY_REFLAP_MIN * 2);
        assert_eq!(reflap_hold(3), DISCOVERY_REFLAP_MIN * 4);
        assert_eq!(reflap_hold(5), DISCOVERY_REFLAP_MAX);
        assert_eq!(reflap_hold(u32::MAX), DISCOVERY_REFLAP_MAX);
        // At most one reset an hour in the worst case, and the hold is longer
        // than the detection itself from the first return.
        assert!(DISCOVERY_REFLAP_MIN > DISCOVERY_STUCK_AFTER);
        assert!(DISCOVERY_REFLAP_WINDOW > DISCOVERY_STUCK_AFTER);
    }

    /// No adapter has this index. Machines with no Bluetooth in the kernel at
    /// all (a CI runner) refuse the socket instead, which is an error, not a panic.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_absent_adapter_reads_as_absent() {
        match platform::counters(u16::MAX) {
            Ok(found) => assert_eq!(found, None),
            Err(e) => assert!(e.raw_os_error().is_some(), "{e}"),
        }
    }

    const DEAF: Duration = DEAF_AFTER;

    #[test]
    fn the_2026_11_11_deaf_controller_is_reported_at_the_limit_and_not_before() {
        // Every light dropped, the controller answered every command, and not one
        // advertising report arrived for six hours.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DeafTracker::default();
        for s in (0..DEAF.as_secs()).step_by(5) {
            assert_eq!(d.observe(4_242, 0, at(s), DEAF), DeafEdge::Steady, "at {s} s");
        }
        assert_eq!(d.observe(4_242, 0, at(DEAF.as_secs()), DEAF), DeafEdge::Deaf { silent_for: DEAF });
        assert!(d.deaf());
        // Reported once; it stays deaf while nothing is heard.
        for s in (185..20_000).step_by(5) {
            assert_eq!(d.observe(4_242, 0, at(s), DEAF), DeafEdge::Steady);
            assert!(d.deaf());
        }
        // One report ends it.
        assert_eq!(d.observe(4_243, 0, at(20_000), DEAF), DeafEdge::Hearing { after: Duration::from_secs(20_000 - 180) });
        assert!(!d.deaf());
    }

    #[test]
    fn a_working_controller_with_every_light_missing_is_never_deaf() {
        // Lights off or out of range, but the house is full of other devices:
        // reports keep arriving, however long no light connects.
        let t0 = Instant::now();
        let mut d = DeafTracker::default();
        for tick in 0..20_000u64 {
            let reports = tick / 3; // one now and then is enough
            assert_eq!(d.observe(reports, 0, t0 + Duration::from_secs(tick * 5), DEAF), DeafEdge::Steady, "tick {tick}");
        }
    }

    #[test]
    fn silence_with_a_light_connected_is_not_deafness() {
        // Every light connected = no light advertising and no scan running, so
        // nothing is heard, rightly. And with a light connected a power-cycle
        // would cost something; the stall check judges that link instead.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DeafTracker::default();
        for s in (0..100_000).step_by(5) {
            assert_eq!(d.observe(7, 3, at(s), DEAF), DeafEdge::Steady);
        }
        // The last session ends: the clock starts THEN, not at the first sample.
        assert_eq!(d.observe(7, 0, at(100_000), DEAF), DeafEdge::Steady);
        assert_eq!(d.observe(7, 0, at(100_000 + DEAF.as_secs() - 1), DEAF), DeafEdge::Steady);
        assert!(matches!(d.observe(7, 0, at(100_000 + DEAF.as_secs()), DEAF), DeafEdge::Deaf { .. }));
    }

    #[test]
    fn a_session_alone_does_not_end_reported_deafness() {
        // A session can be a stale platform record; a light that really came
        // back was heard advertising first.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DeafTracker::default();
        assert_eq!(d.observe(1, 0, at(0), DEAF), DeafEdge::Steady);
        assert!(matches!(d.observe(1, 0, at(DEAF.as_secs()), DEAF), DeafEdge::Deaf { .. }));
        assert_eq!(d.observe(1, 2, at(400), DEAF), DeafEdge::Steady);
        assert!(d.deaf());
    }

    #[test]
    fn a_report_restarts_the_silence_clock() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DeafTracker::default();
        assert_eq!(d.observe(1, 0, at(0), DEAF), DeafEdge::Steady);
        assert_eq!(d.observe(1, 0, at(170), DEAF), DeafEdge::Steady);
        assert_eq!(d.observe(2, 0, at(175), DEAF), DeafEdge::Steady, "heard just in time");
        assert_eq!(d.observe(2, 0, at(180), DEAF), DeafEdge::Steady, "the clock starts again here");
        assert_eq!(d.observe(2, 0, at(359), DEAF), DeafEdge::Steady);
        assert!(matches!(d.observe(2, 0, at(360), DEAF), DeafEdge::Deaf { .. }));
    }

    #[test]
    fn forgetting_deafness_starts_from_a_new_baseline() {
        // After a recovery step cleared it, or while the listener is down.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut d = DeafTracker::default();
        assert_eq!(d.observe(1, 0, at(0), DEAF), DeafEdge::Steady);
        assert!(matches!(d.observe(1, 0, at(DEAF.as_secs()), DEAF), DeafEdge::Deaf { .. }));
        d.forget();
        assert!(!d.deaf());
        // A count that changed across the gap is a baseline, not "hearing".
        assert_eq!(d.observe(9, 0, at(500), DEAF), DeafEdge::Steady);
        assert_eq!(d.observe(9, 0, at(500 + DEAF.as_secs() - 5), DEAF), DeafEdge::Steady);
    }

    #[test]
    fn a_deaf_clock_running_backwards_saturates() {
        let t0 = Instant::now() + Duration::from_secs(1_000);
        let mut d = DeafTracker::default();
        assert_eq!(d.observe(1, 0, t0, DEAF), DeafEdge::Steady);
        assert_eq!(d.observe(1, 0, t0 - Duration::from_secs(500), DEAF), DeafEdge::Steady);
    }

    #[test]
    fn only_advertising_reports_count() {
        // Layouts as btmon decodes them on the rig: [type, event, len, subevent, ...].
        let extended_adv = [0x04, 0x3E, 0x2A, 0x0D, 0x01, 0x13, 0x00];
        let legacy_adv = [0x04, 0x3E, 0x1A, 0x02, 0x01, 0x00];
        let direct_adv = [0x04, 0x3E, 0x12, 0x0B, 0x01];
        for p in [&extended_adv[..], &legacy_adv, &direct_adv] {
            assert!(is_adv_report(p), "{p:02x?}");
        }
        let not_reports: [&[u8]; 7] = [
            &[0x04, 0x0E, 0x04, 0x02, 0x12, 0x20, 0x12], // Command Complete (Remove From Accept List)
            &[0x04, 0x3E, 0x1F, 0x0A, 0x00],             // LE Enhanced Connection Complete
            &[0x04, 0x3E, 0x0B, 0x03, 0x00],             // LE Connection Update Complete
            &[0x04, 0x05, 0x04, 0x00],                   // Disconnection Complete
            &[0x02, 0x3E, 0x0D, 0x0D],                   // ACL data that happens to look alike
            &[0x04, 0x3E, 0x0D],                         // truncated before the subevent
            &[],
        ];
        for p in not_reports {
            assert!(!is_adv_report(p), "{p:02x?}");
        }
    }

    /// An extended report (24 fixed bytes, then the data) for `addr` in the
    /// controller's byte order.
    fn ext_report(addr: [u8; 6], data: &[u8]) -> Vec<u8> {
        let mut r = vec![0x13, 0x00, 0x01];
        r.extend(addr);
        r.extend([0x01, 0x00, 0xFF, 0x7F, 0xB0, 0x00, 0x00, 0x00]);
        r.extend([0u8; 6]);
        r.push(data.len() as u8);
        r.extend(data);
        r
    }

    fn event(sub: u8, reports: &[Vec<u8>]) -> Vec<u8> {
        let mut body = vec![sub, reports.len() as u8];
        for r in reports {
            body.extend(r);
        }
        let mut p = vec![0x04, 0x3E, body.len() as u8];
        p.extend(body);
        p
    }

    // TL120C 2 (CB:33:5A:EE:5A:7C) as the controller sends it, and a neighbour.
    const TL: [u8; 6] = [0x7C, 0x5A, 0xEE, 0x5A, 0x33, 0xCB];
    const OTHER: [u8; 6] = [1, 2, 3, 4, 5, 6];

    #[test]
    fn every_report_in_an_advertising_event_is_read() {
        // Checking only the first report let a muted light through on the rig.
        let ext = event(0x0D, &[ext_report(OTHER, &[9, 9, 9]), ext_report(TL, &[1, 2])]);
        assert_eq!(adv_addresses(&ext), vec![OTHER, TL]);
        let legacy = |a: [u8; 6], data: &[u8]| {
            let mut r = vec![0x00, 0x01];
            r.extend(a);
            r.push(data.len() as u8);
            r.extend(data);
            r.push(0xB0);
            r
        };
        assert_eq!(adv_addresses(&event(0x02, &[legacy(OTHER, &[7, 7]), legacy(TL, &[])])), vec![OTHER, TL]);
        let mut directed = vec![0x01, 0x01];
        directed.extend(TL);
        directed.extend([0x01, 9, 9, 9, 9, 9, 9, 0xB0]);
        assert_eq!(adv_addresses(&event(0x0B, &[directed])), vec![TL]);
    }

    #[test]
    fn a_truncated_or_foreign_packet_yields_what_it_holds_and_no_more() {
        let full = event(0x0D, &[ext_report(OTHER, &[]), ext_report(TL, &[5])]);
        // Cut inside the second report's address: the first still counts.
        assert_eq!(adv_addresses(&full[..5 + 24 + 5]), vec![OTHER]);
        assert!(adv_addresses(&[0x04, 0x0E, 0x04, 0x01, 0x42, 0x20, 0x00]).is_empty(), "Command Complete");
        assert!(adv_addresses(&[0x04, 0x3E, 0x13, 0x0A, 0x01]).is_empty(), "LE Enhanced Connection Complete");
        assert!(adv_addresses(&[0x02, 0x3E, 0x0D, 0x0D, 0x01]).is_empty(), "ACL data");
        assert!(adv_addresses(&[]).is_empty());
    }

    #[test]
    fn only_configured_lights_are_noted_and_in_the_configs_byte_order() {
        let t0 = Instant::now();
        let heard = Heard::new([[0xCB, 0x33, 0x5A, 0xEE, 0x5A, 0x7C]]);
        assert_eq!(heard.last([0xCB, 0x33, 0x5A, 0xEE, 0x5A, 0x7C]), None);
        heard.note(&event(0x0D, &[ext_report(OTHER, &[])]), t0);
        assert!(heard.last.lock().unwrap().is_empty(), "a neighbour is not kept");
        heard.note(&event(0x0D, &[ext_report(OTHER, &[]), ext_report(TL, &[])]), t0 + Duration::from_secs(3));
        assert_eq!(heard.last([0xCB, 0x33, 0x5A, 0xEE, 0x5A, 0x7C]), Some(t0 + Duration::from_secs(3)));
        assert_eq!(heard.last([0x7C, 0x5A, 0xEE, 0x5A, 0x33, 0xCB]), None, "byte order matters");
    }

    /// The setsockopt and bind take whatever bytes they are given, so a layout
    /// that drifted would set some other filter, silently.
    #[cfg(target_os = "linux")]
    #[test]
    fn hci_socket_structs_have_the_kernels_layout() {
        use platform::{HciFilter, SockAddrHci};
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<SockAddrHci>(), 6);
        assert_eq!(size_of::<HciFilter>(), 16);
        assert_eq!(offset_of!(HciFilter, event_mask), 4);
        assert_eq!(offset_of!(HciFilter, opcode), 12);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_filter_asks_for_le_meta_events_and_notices_when_they_are_masked_out() {
        let f = platform::le_meta_filter();
        assert_eq!(f.type_mask, 1 << 4, "events only");
        assert_eq!(f.event_mask, [0, 1 << 30], "0x3E is bit 30 of the second word");
        assert!(platform::passes_le_meta(&f));
        // What a socket without CAP_NET_RAW gets back: LE Meta masked away.
        let masked = platform::HciFilter { event_mask: [0, 0], ..platform::le_meta_filter() };
        assert!(!platform::passes_le_meta(&masked));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn no_advertising_socket_opens_for_an_absent_adapter() {
        assert!(platform::open_for_test(0xFFFE).is_err());
        // 0xFFFF is HCI_DEV_NONE, which the kernel binds to every adapter at
        // once (found by this test's first version): it must never be used.
        let e = platform::open_for_test(0xFFFF).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENODEV));
    }
}
