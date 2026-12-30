//! Links the controller still holds and the system has lost track of.
//!
//! When the kernel gives up on a connect in the very moment it succeeds, its
//! cancel comes too late, and it throws the news of the link away together with
//! its record of the attempt (seen with 6.1 on 2026-12-30, still so in the newest).
//! Nobody hangs up then. The light counts itself connected and falls silent, so
//! it is never found again, and there is no connection in any list to close.
//!
//! The controller did say which link it had made, though, and the bridge listens
//! to it anyway (`hci.rs`). So every link it reports is noted here until it reports
//! the end of it. One to a light of ours that the kernel does not know about after
//! [`LOST_AFTER`] is asked for at the controller, and closed if it is still there.
//! No other link is touched. Linux only.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, warn};

use crate::hci::{self, KernelConn, LinkEvent};
use crate::links::{KernelLinks, READ_EVERY};
use crate::status::{Status, Tone};
use crate::{clock, config};

/// How long the kernel gets to enter a link into its list. It does so at once, or
/// never.
const LOST_AFTER: Duration = Duration::from_secs(10);
/// How soon to try again when a link was not closed, and how often.
const AGAIN_AFTER: Duration = Duration::from_secs(60);
const TRIES: u32 = 3;

/// The links of this process's adapters. It has to outlive a restart of the bridge
/// inside the process, which is a moment when lights are connected to.
pub static REPORTED: Reported = Reported(Mutex::new(BTreeMap::new()));

/// Every link the controller has reported and not reported the end of, by
/// adapter and handle.
#[derive(Debug, Default)]
pub struct Reported(Mutex<BTreeMap<(u16, u16), Made>>);

#[derive(Debug, Clone, Copy)]
struct Made {
    mac: [u8; 6],
    at: Instant,
    /// How often it was closed without coming to an end.
    tries: u32,
}

impl Reported {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<(u16, u16), Made>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Take in a packet read from adapter `index`'s raw HCI socket.
    pub fn note(&self, index: u16, packet: &[u8], now: Instant) {
        match hci::link_event(packet) {
            Some(LinkEvent::Made { handle, mac }) => {
                let mut links = self.lock();
                // A light has one link at a time, so an older one has ended.
                links.retain(|&(i, _), made| i != index || made.mac != mac);
                links.insert((index, handle), Made { mac, at: now, tries: 0 });
            }
            Some(LinkEvent::Ended { handle }) => self.over(index, handle),
            None => {}
        }
    }

    fn over(&self, index: u16, handle: u16) {
        self.lock().remove(&(index, handle));
    }

    /// A link to one of `lights` that the kernel's list `conns`, read at `read_at`,
    /// knows nothing about although it has had the time.
    fn lost(&self, index: u16, lights: &[[u8; 6]], read_at: Instant, conns: &[KernelConn]) -> Option<(u16, [u8; 6])> {
        self.lock()
            .iter()
            .filter(|(&(i, _), made)| i == index && lights.contains(&made.mac))
            .filter(|(_, made)| read_at >= made.at + LOST_AFTER)
            // By its address too: while the kernel is still at work on one, it has no
            // handle for it.
            .find(|(&(_, handle), made)| conns.iter().all(|c| c.handle != handle && c.addr != made.mac))
            .map(|(&(_, handle), made)| (handle, made.mac))
    }

    /// It was closed. If its end is not reported, it comes up again after a while;
    /// `false` when that has been often enough.
    fn closed(&self, index: u16, handle: u16, now: Instant) -> bool {
        let mut links = self.lock();
        let Some(made) = links.get_mut(&(index, handle)) else { return true };
        made.tries += 1;
        made.at = now + AGAIN_AFTER - LOST_AFTER;
        let again = made.tries < TRIES;
        if !again {
            links.remove(&(index, handle));
        }
        again
    }
}

/// Look for such links on adapter `index` for as long as the bridge runs. Never
/// returns.
pub async fn watch(adapter: &str, index: u16, links: &KernelLinks, status: &Status) {
    let mut tick = interval(READ_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some((read_at, conns)) = links.list(clock::now()) else { continue };
        let Some((handle, mac)) = REPORTED.lost(index, links.lights(), read_at, &conns) else { continue };
        let mac = config::format_mac(mac);
        let label = status.label(&mac).unwrap_or_else(|| mac.clone());
        match hci::hang_up(index, handle).await {
            Ok(true) => {
                warn!(
                    adapter = %adapter, light = %label, handle,
                    "the adapter still held a link to this light that the system had lost track of, so the \
                     light could not be found; closed it"
                );
                status.event(Tone::Warn, &label, "leftover", "closed a leftover link", clock::now());
                if !REPORTED.closed(index, handle, clock::now()) {
                    warn!(
                        adapter = %adapter, light = %label, handle,
                        "the adapter does not let go of that link; switch the light off and on, or reset Bluetooth"
                    );
                }
            }
            Ok(false) => {
                debug!(adapter = %adapter, light = %label, handle, "a link the kernel does not know has ended by itself");
                REPORTED.over(index, handle);
            }
            // The kernel is busy with some connection: at the next look.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => {
                debug!(adapter = %adapter, light = %label, handle, error = %e, "could not ask the controller about a leftover link");
                REPORTED.closed(index, handle, clock::now());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: [u8; 6] = [0xC0, 0xFF, 0xEE, 0x00, 0x00, 0x01];
    const B: [u8; 6] = [0xC0, 0xFF, 0xEE, 0x00, 0x00, 0x02];
    const SEC: Duration = Duration::from_secs(1);

    fn made(handle: u8, mac: [u8; 6]) -> Vec<u8> {
        let mut p = vec![0x04, 0x3E, 31, 0x0A, 0, handle, 0, 0, 1];
        p.extend(mac.iter().rev());
        p.resize(34, 0);
        p
    }

    fn ended(handle: u8) -> Vec<u8> {
        vec![0x04, 0x05, 4, 0, handle, 0, 0x16]
    }

    fn conn(handle: u16, addr: [u8; 6], state: u16) -> KernelConn {
        KernelConn { addr, handle, state }
    }

    #[test]
    fn a_link_the_kernel_never_listed_is_found() {
        let (r, t0) = (Reported::default(), Instant::now());
        r.note(0, &made(16, B), t0);
        r.note(0, &made(19, A), t0 + SEC);
        let known = [conn(16, B, 1)];
        let lost = |at, conns: &[KernelConn]| r.lost(0, &[A, B], at, conns);
        // The kernel gets its time, by the reading's own clock.
        assert_eq!(lost(t0 + 10 * SEC, &known), None);
        assert_eq!(lost(t0 + 11 * SEC, &known), Some((19, A)));
        // It is in there, or something is still going on with that light.
        assert_eq!(lost(t0 + 60 * SEC, &[known[0], conn(19, A, 1)]), None);
        assert_eq!(lost(t0 + 60 * SEC, &[known[0], conn(0x0F01, A, 5)]), None);
        assert_eq!(lost(t0 + 60 * SEC, &[known[0], conn(19, B, 1)]), None, "the handle is somebody's");
        // Not a light of ours, or another adapter.
        assert_eq!(r.lost(0, &[B], t0 + 60 * SEC, &known), None);
        assert_eq!(r.lost(1, &[A, B], t0 + 60 * SEC, &known), None);
        // It ended after all.
        r.note(1, &ended(19), t0 + 61 * SEC);
        assert_eq!(lost(t0 + 62 * SEC, &known), Some((19, A)), "that was another adapter's");
        r.note(0, &ended(19), t0 + 63 * SEC);
        assert_eq!(lost(t0 + 64 * SEC, &known), None);
    }

    #[test]
    fn a_light_has_one_link_and_a_handle_is_used_again() {
        let (r, t0) = (Reported::default(), Instant::now());
        r.note(0, &made(19, A), t0);
        r.note(0, &made(20, A), t0 + 60 * SEC);
        assert_eq!(r.lost(0, &[A], t0 + 65 * SEC, &[]), None, "the first one is over, the second is new");
        assert_eq!(r.lost(0, &[A], t0 + 70 * SEC, &[]), Some((20, A)));
        r.note(0, &made(20, B), t0 + 71 * SEC);
        assert_eq!(r.lost(0, &[A, B], t0 + 90 * SEC, &[conn(20, B, 1)]), None);
    }

    #[test]
    fn a_link_that_will_not_end_is_closed_three_times() {
        let (r, t0) = (Reported::default(), Instant::now());
        r.note(0, &made(19, A), t0);
        let mut at = t0 + 10 * SEC;
        for n in 1..=3 {
            assert_eq!(r.lost(0, &[A], at, &[]), Some((19, A)));
            assert_eq!(r.closed(0, 19, at), n < 3);
            assert_eq!(r.lost(0, &[A], at + 59 * SEC, &[]), None, "not again at once");
            at += 60 * SEC;
        }
        assert_eq!(r.lost(0, &[A], at + 3600 * SEC, &[]), None);
        assert!(r.closed(0, 19, at), "one that has ended is no trouble");
    }
}
