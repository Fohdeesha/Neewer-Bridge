//! The lights' links as the kernel sees them.
//!
//! BlueZ can go on calling a light connected after the kernel has lost its
//! link: a controller that stalls for a while leaves connections the kernel
//! never finishes closing, and tells BlueZ nothing. Every command to such a
//! light is accepted and goes nowhere.
//!
//! So the kernel's connection list is read every few seconds into
//! [`KernelLinks`], and each session compares it with what the platform says
//! ([`LinkWatch`]). Empty off Linux, which leaves the platform's word standing.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, info, warn};

use crate::clock;
use crate::hci::{self, KernelConn};

/// How often the list is read.
pub const READ_EVERY: Duration = Duration::from_secs(5);
/// A reading older than this says nothing: two in a row have gone missing.
pub const MAX_AGE: Duration = Duration::from_secs(15);
/// How long a check waits for a reading taken after it began: one period, and
/// some.
pub const FRESH_READING_WAIT: Duration = Duration::from_secs(8);
/// How long the kernel may hold no working link to a light the platform calls
/// connected before the platform's record counts as stale. A link that closes
/// normally is gone within its supervision timeout: 4 s for these lights, and
/// never more than 32 s.
pub const HALF_CLOSED_AFTER: Duration = Duration::from_secs(30);

/// `BT_CONNECTED` and `BT_CONFIG`: the kernel's states for a link that carries
/// data (`include/net/bluetooth/bluetooth.h`).
const UP_STATES: [u16; 2] = [BT_CONNECTED, 7];
const BT_CONNECTED: u16 = 1;
/// `BT_DISCONN`: being closed.
pub const BT_DISCONN: u16 = 8;

/// What the kernel says about one light's link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkView {
    /// A connection to it that carries data.
    Up,
    /// None that does: `state` is the first one's, or `None` when the kernel
    /// holds no connection to it at all.
    Down { state: Option<u16> },
}

/// The kernel's view of the link to `mac` (config byte order). Pure.
pub fn view(conns: &[KernelConn], mac: [u8; 6]) -> LinkView {
    let mut first = None;
    for c in conns.iter().filter(|c| c.addr == mac) {
        if UP_STATES.contains(&c.state) {
            return LinkView::Up;
        }
        first.get_or_insert(c.state);
    }
    LinkView::Down { state: first }
}

/// Whether the kernel is closing a connection to `mac`, and has none that
/// works. Pure.
pub fn is_closing(conns: &[KernelConn], mac: [u8; 6]) -> bool {
    conns.iter().any(|c| c.addr == mac && c.state == BT_DISCONN) && view(conns, mac) != LinkView::Up
}

/// Whether any connection carries data, to a light or to anything else. Pure.
pub fn any_up(conns: &[KernelConn]) -> bool {
    conns.iter().any(|c| UP_STATES.contains(&c.state))
}

/// Whether every connection is up: the kernel is not making one, setting it up
/// or closing it. Pure.
pub fn settled(conns: &[KernelConn]) -> bool {
    conns.iter().all(|c| c.state == BT_CONNECTED)
}

/// One reading of a light's link: what the kernel said, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkReading {
    pub at: Instant,
    pub view: LinkView,
}

/// The kernel's connection list as last read by [`keep_reading`]. Holds nothing
/// off Linux, or while it cannot be read.
#[derive(Debug, Default)]
pub struct KernelLinks {
    /// The configured lights.
    lights: Vec<[u8; 6]>,
    reading: Mutex<Option<(Instant, Vec<KernelConn>)>>,
}

impl KernelLinks {
    pub fn new(lights: Vec<[u8; 6]>) -> Self {
        Self { lights, ..Self::default() }
    }

    /// The configured lights.
    pub fn lights(&self) -> &[[u8; 6]] {
        &self.lights
    }

    fn lock(&self) -> MutexGuard<'_, Option<(Instant, Vec<KernelConn>)>> {
        self.reading.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn store(&self, at: Instant, conns: Vec<KernelConn>) {
        *self.lock() = Some((at, conns));
    }

    pub fn forget(&self) {
        *self.lock() = None;
    }

    /// The latest reading, if it is recent enough to mean something.
    pub fn list(&self, now: Instant) -> Option<(Instant, Vec<KernelConn>)> {
        self.lock().as_ref().filter(|(at, _)| now.saturating_duration_since(*at) <= MAX_AGE).cloned()
    }

    /// A reading taken at or after `asked`, waiting up to
    /// [`FRESH_READING_WAIT`] for one. `None` at once while nothing is read.
    pub async fn fresh_list(&self, asked: Instant) -> Option<Vec<KernelConn>> {
        loop {
            let now = clock::now();
            match self.list(now) {
                Some((at, conns)) if at >= asked => return Some(conns),
                _ if self.lock().is_none() || now.saturating_duration_since(asked) >= FRESH_READING_WAIT => return None,
                _ => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        }
    }

    /// The latest reading of the link to `mac`, if it was taken at or after
    /// `since` and is recent enough.
    pub fn latest(&self, mac: [u8; 6], now: Instant, since: Instant) -> Option<LinkReading> {
        let (at, conns) = self.list(now)?;
        (at >= since).then(|| LinkReading { at, view: view(&conns, mac) })
    }

    /// Whether anything that is not a configured light is connected through the
    /// adapter, as far as is known.
    pub fn others_up(&self, now: Instant) -> bool {
        self.list(now).is_some_and(|(_, mut conns)| {
            conns.retain(|c| !self.lights.contains(&c.addr));
            any_up(&conns)
        })
    }

    /// One line on what the kernel holds, for the log.
    pub fn summary(&self, now: Instant) -> String {
        match self.list(now) {
            None => "unknown".into(),
            Some((_, conns)) if conns.is_empty() => "none".into(),
            Some((_, conns)) => conns
                .iter()
                .map(|c| format!("{} {}", crate::config::format_mac(c.addr), state_name(c.state)))
                .collect::<Vec<_>>()
                .join(", "),
        }
    }
}

/// A word for the kernel's state of a connection.
pub fn state_name(state: u16) -> &'static str {
    match state {
        1 | 7 => "up",
        5 | 6 => "connecting",
        BT_DISCONN => "closing",
        9 => "closed",
        _ => "in an unknown state",
    }
}

/// Read adapter `index`'s connection list into `links` every [`READ_EVERY`].
/// Never returns. The kernel takes a lock for it, so unlike the counters it
/// could block: each read runs off the runtime, one at a time, and a slow one
/// is picked up when it is done.
pub async fn keep_reading(adapter: &str, index: u16, links: &KernelLinks) {
    let mut tick = interval(READ_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut unreadable = false;
    loop {
        tick.tick().await;
        let read = tokio::task::spawn_blocking(move || hci::connections(index));
        match read.await.unwrap_or_else(|e| Err(std::io::Error::other(e))) {
            Ok(Some(conns)) => {
                if std::mem::take(&mut unreadable) {
                    info!(adapter = %adapter, "the kernel's connection list can be read again");
                }
                links.store(clock::now(), conns);
            }
            // The adapter has gone; the presence check deals with that.
            Ok(None) => {
                debug!(adapter = %adapter, "the adapter is not there to read its connections");
                links.forget();
            }
            Err(e) => {
                links.forget();
                if !std::mem::replace(&mut unreadable, true) {
                    warn!(
                        adapter = %adapter, error = %e,
                        "cannot read the kernel's connection list: a light whose link the kernel has \
                         dropped while the platform still calls it connected will not be noticed \
                         until this clears"
                    );
                }
            }
        }
    }
}

/// What one reading means for a session. See [`LinkWatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEdge {
    /// The link works, or nothing says otherwise.
    Fine,
    /// No working link in the kernel, but not for long enough yet.
    Doubtful,
    /// No working link in the kernel for too long.
    Gone(HalfClosed),
}

/// Turns the kernel's readings of one session's link into a verdict. Pure. Only
/// a NEW reading moves it, by the reading's own time, so looking at one twice
/// counts once; and a missing one neither starts nor ends a run.
#[derive(Debug, Default)]
pub struct LinkWatch {
    down_since: Option<Instant>,
    last_at: Option<Instant>,
}

impl LinkWatch {
    pub fn observe(&mut self, reading: Option<LinkReading>) -> LinkEdge {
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
                if down_for >= HALF_CLOSED_AFTER {
                    LinkEdge::Gone(HalfClosed { down_for, state })
                } else {
                    LinkEdge::Doubtful
                }
            }
        }
    }
}

/// The platform says connected, and the kernel has had no working link to the
/// light for `down_for`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HalfClosed {
    pub down_for: Duration,
    /// The kernel's state for the link, or `None` when it holds none.
    pub state: Option<u16>,
}

/// Whether a light's platform record is stale: the platform says connected, and
/// the kernel holds no working link. With no reading to go by, the platform's
/// word stands. Pure.
pub fn record_stale(platform_connected: bool, kernel: Option<LinkView>) -> bool {
    platform_connected && kernel != Some(LinkView::Up)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernel_is_settled_when_every_connection_is_up() {
        let conn = |state| KernelConn { addr: [1; 6], handle: 16, state };
        assert!(settled(&[]) && settled(&[conn(1), conn(1)]));
        for state in [5, 6, 7, BT_DISCONN, 9] {
            assert!(!settled(&[conn(1), conn(state)]), "{state}");
        }
    }

    const TL97C: [u8; 6] = [0xF2, 0x43, 0xCF, 0xE2, 0x23, 0xD2];
    const TL120C: [u8; 6] = [0xD6, 0x50, 0xF2, 0xF6, 0xBB, 0x1B];

    fn conn(addr: [u8; 6], state: u16) -> KernelConn {
        KernelConn { addr, handle: 1, state }
    }

    #[test]
    fn only_a_connected_or_setting_up_link_counts_as_up() {
        assert_eq!(view(&[conn(TL97C, 1)], TL97C), LinkView::Up);
        assert_eq!(view(&[conn(TL97C, 7)], TL97C), LinkView::Up);
        for state in [2, 3, 4, 5, 6, 8, 9] {
            assert_eq!(view(&[conn(TL97C, state)], TL97C), LinkView::Down { state: Some(state) }, "state {state}");
        }
        // No connection at all: the kernel has already cleared it away.
        assert_eq!(view(&[], TL97C), LinkView::Down { state: None });
        // Somebody else's link says nothing about this light.
        assert_eq!(view(&[conn(TL120C, 1)], TL97C), LinkView::Down { state: None });
        // An old connection stuck closing next to a new one that works: up.
        assert_eq!(view(&[conn(TL97C, 8), conn(TL97C, 1)], TL97C), LinkView::Up);
        assert_eq!(view(&[conn(TL97C, 1), conn(TL97C, 8)], TL97C), LinkView::Up);
    }

    #[test]
    fn a_list_after_a_stall_reads_as_two_lights_down() {
        // As `hcitool con` printed it, hours after one.
        let list = [
            conn([0xFA, 0xF8, 0xA9, 0xB9, 0x41, 0x1C], 1),
            conn([0xCB, 0x33, 0x5A, 0xEE, 0x5A, 0x7C], 1),
            conn(TL97C, 8),
            conn(TL120C, 8),
        ];
        assert_eq!(view(&list, TL97C), LinkView::Down { state: Some(BT_DISCONN) });
        assert_eq!(view(&list, TL120C), LinkView::Down { state: Some(BT_DISCONN) });
        assert_eq!(view(&list, [0xCB, 0x33, 0x5A, 0xEE, 0x5A, 0x7C]), LinkView::Up);
    }

    #[test]
    fn an_old_or_missing_connection_list_says_nothing() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let links = KernelLinks::default();
        assert_eq!(links.latest(TL97C, at(1), at(0)), None, "nothing read yet");
        assert_eq!(links.summary(at(1)), "unknown");
        links.store(at(100), vec![conn(TL97C, 8), conn(TL120C, 1)]);
        let read = |now, since| links.latest(TL97C, now, since);
        assert_eq!(read(at(100), at(0)), down(at(100), Some(8)));
        assert!(read(at(100) + MAX_AGE, at(0)).is_some(), "at the limit");
        assert_eq!(read(at(101) + MAX_AGE, at(0)), None, "too old");
        // Taken before the session started: it describes an earlier link.
        assert_eq!(read(at(100), at(101)), None);
        assert!(read(at(100), at(100)).is_some());
        // A clock running backwards saturates.
        assert!(read(at(50), at(0)).is_some());
        assert_eq!(links.summary(at(100)), "F2:43:CF:E2:23:D2 closing, D6:50:F2:F6:BB:1B up");
        links.store(at(101), Vec::new());
        assert_eq!(links.summary(at(101)), "none");
        links.forget();
        assert_eq!(links.latest(TL97C, at(101), at(0)), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fresh_reading_is_one_taken_after_asking() {
        let links = std::sync::Arc::new(KernelLinks::default());
        let asked = clock::now();
        assert_eq!(links.fresh_list(asked).await, None, "nothing is being read");
        assert_eq!(clock::now(), asked, "and that is known at once");
        // One from before does not count; the next one does.
        links.store(asked, vec![conn(TL97C, 8)]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (l, asked) = (links.clone(), clock::now());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(4)).await;
            l.store(clock::now(), vec![]);
        });
        assert_eq!(links.fresh_list(asked).await, Some(vec![]));
        // None came: give up after a while.
        let asked = clock::now() + Duration::from_millis(1);
        assert_eq!(links.fresh_list(asked).await, None);
    }

    #[test]
    fn only_a_connection_at_bt_disconn_with_nothing_working_is_is_closing() {
        assert!(is_closing(&[conn(TL97C, BT_DISCONN)], TL97C));
        // A working connection next to it: the light is reachable.
        assert!(!is_closing(&[conn(TL97C, BT_DISCONN), conn(TL97C, 1)], TL97C));
        for state in [1, 2, 5, 6, 7, 9] {
            assert!(!is_closing(&[conn(TL97C, state)], TL97C), "state {state}");
        }
        assert!(!is_closing(&[], TL97C));
        assert!(!is_closing(&[conn(TL120C, BT_DISCONN)], TL97C), "somebody else's");
    }

    fn down(at: Instant, state: Option<u16>) -> Option<LinkReading> {
        Some(LinkReading { at, view: LinkView::Down { state } })
    }

    fn up(at: Instant) -> Option<LinkReading> {
        Some(LinkReading { at, view: LinkView::Up })
    }

    #[test]
    fn a_half_closed_link_is_reported_at_the_limit_and_not_before() {
        // What a stall leaves behind: the kernel at BT_DISCONN for good, BlueZ
        // still "connected", read every 5 s.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = LinkWatch::default();
        assert_eq!(w.observe(up(at(0))), LinkEdge::Fine);
        for s in (5..35).step_by(5) {
            assert_eq!(w.observe(down(at(s), Some(BT_DISCONN))), LinkEdge::Doubtful, "at {s} s");
        }
        assert_eq!(
            w.observe(down(at(35), Some(BT_DISCONN))),
            LinkEdge::Gone(HalfClosed { down_for: HALF_CLOSED_AFTER, state: Some(BT_DISCONN) })
        );
    }

    #[test]
    fn a_healthy_link_never_reads_as_half_closed_however_long_it_runs() {
        let t0 = Instant::now();
        let mut w = LinkWatch::default();
        for s in (0..500_000u64).step_by(5) {
            assert_eq!(w.observe(up(t0 + Duration::from_secs(s))), LinkEdge::Fine);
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
            assert_eq!(w.observe(up(at(base))), LinkEdge::Fine);
            for s in [5, 10, 15, 20, 25] {
                assert_eq!(w.observe(down(at(base + s), Some(BT_DISCONN))), LinkEdge::Doubtful);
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
            assert_eq!(w.observe(one), LinkEdge::Doubtful);
        }
        // An older reading arriving late changes nothing either.
        assert_eq!(w.observe(up(at(0))), LinkEdge::Doubtful);
        assert_eq!(w.observe(down(at(29), None)), LinkEdge::Doubtful);
        assert_eq!(w.observe(down(at(30), None)), LinkEdge::Gone(HalfClosed { down_for: HALF_CLOSED_AFTER, state: None }));
    }

    #[test]
    fn a_missing_reading_neither_starts_nor_ends_a_run() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Nothing to read at all (Windows, or the list cannot be read): fine.
        let mut w = LinkWatch::default();
        for _ in 0..1_000 {
            assert_eq!(w.observe(None), LinkEdge::Fine);
        }
        // Down, then readings missing for a while, then down again: the run
        // kept going through the gap.
        assert_eq!(w.observe(down(at(0), Some(8))), LinkEdge::Doubtful);
        assert_eq!(w.observe(None), LinkEdge::Doubtful);
        assert!(matches!(w.observe(down(at(40), Some(8))), LinkEdge::Gone(_)));
        // Up ends it; the next run starts from its own first reading.
        let mut w = LinkWatch::default();
        assert_eq!(w.observe(down(at(0), Some(8))), LinkEdge::Doubtful);
        assert_eq!(w.observe(up(at(20))), LinkEdge::Fine);
        assert_eq!(w.observe(down(at(25), Some(8))), LinkEdge::Doubtful);
        assert_eq!(w.observe(down(at(54), Some(8))), LinkEdge::Doubtful);
        assert!(matches!(w.observe(down(at(55), Some(8))), LinkEdge::Gone(_)));
    }

    #[test]
    fn the_half_closed_limit_outlasts_any_legal_disconnect() {
        // The longest supervision timeout the standard allows is 32 s; one
        // reading period on top keeps a link that closes at the limit safe.
        const { assert!(HALF_CLOSED_AFTER.as_secs() >= 30) };
        const { assert!(READ_EVERY.as_secs() * 2 <= HALF_CLOSED_AFTER.as_secs()) };
        assert!(HALF_CLOSED_AFTER < crate::controller::STALLED_AFTER);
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
        assert!(FRESH_READING_WAIT > READ_EVERY);
        assert!(FRESH_READING_WAIT < MAX_AGE);
    }
}
