//! A light that stays lost, and when the bridge resets the adapter for it.
//!
//! Every other check names a fault it can prove. Now and then a light still
//! cannot be reached for days while the others work, and a reset of the adapter
//! is what brings it back. So a light that is right there, and has not been
//! reached once in [`RESET_AFTER`], gets one, and a second one [`RESET_AGAIN`]
//! later. With every light in that state it comes much sooner.
//!
//! What it takes is strict, because each reset drops every other light:
//!
//! - **It is being heard advertising**, now and all along. A light that has
//!   gone quiet is switched off, out of battery or out of range, and gets a
//!   line in the log, never a reset.
//! - **It has not been reached.** If its link came up and held, even for a
//!   second, while other lights work, the adapter is not what is in the way.
//!   With no other light connected it may well be: an adapter that passes no
//!   data still brings links up. Then only a session that has lasted counts.
//! - **Two for the whole outage**, which only a session of [`SETTLED_AFTER`]
//!   ends. A light that keeps connecting and dropping does not earn new ones,
//!   except that a link that comes up [`RENEWED_AFTER`] the last one does: some
//!   lights never manage a long session.
//!
//! All of it is on top of the budget every reset draws on (`recovery.rs`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::scan::CARRIED_DATA;

/// How long a light is heard advertising without being reached before the first
/// reset. Longer than the outages a weak light recovers from by itself.
pub const RESET_AFTER: Duration = Duration::from_secs(20 * 60);
/// How long after the first reset the second one runs.
pub const RESET_AGAIN: Duration = Duration::from_secs(2 * 3600);
/// The same when nothing has been connected for [`DARK_RESET_AFTER`]. A reset
/// drops nobody then, and there is more to gain from one.
pub const DARK_RESET_AFTER: Duration = Duration::from_secs(5 * 60);
pub const DARK_RESET_AGAIN: Duration = Duration::from_secs(15 * 60);
/// Resets per outage.
pub const MAX_RESETS: u32 = 2;
/// A light not heard for this long is not there, unless scans are further apart
/// ([`heard_within`]).
pub const HEARD_LATELY: Duration = Duration::from_secs(5 * 60);
/// How long a session has to last to end the outage before it.
pub const SETTLED_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long after the last reset it takes for being reached to renew the budget.
pub const RENEWED_AFTER: Duration = Duration::from_secs(24 * 3600);

/// How long a light that is there may go unheard, with scans up to
/// `longest_round` apart: several of them, because one can miss a weak light.
pub fn heard_within(longest_round: Duration) -> Duration {
    HEARD_LATELY.max(longest_round.saturating_mul(3))
}

/// One light's outage. Pure: every method is told the time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outage {
    /// Since when it has had no lasting session (or since the bridge started).
    since: Option<Instant>,
    /// When the session now running began.
    session_from: Option<Instant>,
    /// When its link was last up, however briefly.
    linked_at: Option<Instant>,
    /// Since when it has been heard advertising, without a break and without
    /// being reached.
    knocking_from: Option<Instant>,
    heard_at: Option<Instant>,
    /// Resets run for this outage, and when the last one ran.
    resets: u32,
    last_reset: Option<Instant>,
    /// No reset before this: the budget said to wait.
    not_before: Option<Instant>,
    /// These two are said once.
    quiet_said: bool,
    gave_up_said: bool,
}

/// Every light's [`Outage`], by MAC, for the life of the process: an internal
/// restart of the bridge must not hand a lost light new resets.
pub type Outages = Arc<Mutex<HashMap<[u8; 6], Outage>>>;

impl Outage {
    /// A session began.
    pub fn connected(&mut self, now: Instant) {
        self.session_from = Some(now);
    }

    /// The light has no session. If the one that just ended had lasted, the
    /// outage before it is over and a new one starts; returns whether it had.
    /// `alone`: no other light has one either.
    pub fn not_connected(&mut self, now: Instant, alone: bool) -> bool {
        let lasted = self.session_from.take().map(|from| now.saturating_duration_since(from));
        let settled = lasted.is_some_and(|t| t >= SETTLED_AFTER);
        if settled {
            *self = Self { linked_at: Some(now), ..Self::default() };
        } else if let Some(lasted) = lasted {
            self.link_ended(now, !alone || lasted >= CARRIED_DATA);
        }
        self.since.get_or_insert(now);
        settled
    }

    /// Its link was up until now, if only for a moment. `reached`: and that
    /// says that the adapter is not what keeps it out.
    pub fn link_ended(&mut self, now: Instant, reached: bool) {
        self.linked_at = Some(now);
        if !reached {
            return;
        }
        self.knocking_from = None;
        self.heard_at = None;
        if self.last_reset.is_some_and(|t| now.saturating_duration_since(t) >= RENEWED_AFTER) {
            (self.resets, self.last_reset, self.gave_up_said) = (0, None, false);
        }
    }

    /// It was last heard advertising at `at`, by the controller's own reports.
    /// `within`: see [`heard_within`].
    pub fn heard(&mut self, at: Option<Instant>, within: Duration) {
        let Some(at) = at else { return };
        // Heard before it was lost, or before its link was last up: that does
        // not say it is there now.
        if self.since.is_none_or(|t| at < t) || self.linked_at.is_some_and(|t| at <= t) {
            return;
        }
        let unbroken = self.heard_at.is_some_and(|t| at.saturating_duration_since(t) <= within);
        if !unbroken || self.knocking_from.is_none() {
            self.knocking_from = Some(at);
        }
        self.heard_at = Some(at);
    }

    /// How long it has had no lasting session.
    pub fn lasted(&self, now: Instant) -> Duration {
        self.since.map(|t| now.saturating_duration_since(t)).unwrap_or_default()
    }

    /// Resets run for it so far.
    pub fn resets(&self) -> u32 {
        self.resets
    }

    /// Since when it has been knocking in vain, if a reset is due for that at
    /// `now`: it was heard lately, and long enough after the first time.
    /// `dark_for`: how long there has been nobody for a reset to drop.
    pub fn reset_due(&self, now: Instant, within: Duration, dark_for: Duration) -> Option<Instant> {
        let (from, heard_at) = (self.knocking_from?, self.heard_at?);
        let ago = |t: Instant| now.saturating_duration_since(t);
        let (first, again) = if dark_for >= DARK_RESET_AFTER {
            (DARK_RESET_AFTER, DARK_RESET_AGAIN)
        } else {
            (RESET_AFTER, RESET_AGAIN)
        };
        let due = self.session_from.is_none()
            && self.resets < MAX_RESETS
            && ago(heard_at) <= within
            && heard_at.saturating_duration_since(from) >= first
            && self.last_reset.is_none_or(|t| ago(t) >= again)
            && self.not_before.is_none_or(|t| now >= t);
        due.then_some(from)
    }

    /// A reset ran for it, or was tried.
    pub fn reset_ran(&mut self, now: Instant) {
        self.resets += 1;
        self.last_reset = Some(now);
        self.not_before = None;
    }

    /// The next reset has to wait until `at`. Returns whether that is news.
    pub fn wait_until(&mut self, at: Instant) -> bool {
        self.not_before.replace(at).is_none()
    }

    /// Resets are not allowed at all.
    pub fn never_reset(&mut self) {
        self.resets = MAX_RESETS;
        self.gave_up_said = true;
    }

    /// Whether to say, once, that it has been gone and silent for
    /// [`RESET_AFTER`].
    pub fn quiet_due(&mut self, now: Instant) -> bool {
        let silent_for = |t: Instant| now.saturating_duration_since(t) >= RESET_AFTER;
        let due = !self.quiet_said
            && self.session_from.is_none()
            && self.since.is_some_and(silent_for)
            && self.heard_at.is_none_or(silent_for)
            && self.linked_at.is_none_or(silent_for);
        self.quiet_said |= due;
        due
    }

    /// Whether to say, once, that every reset has been spent and none helped.
    pub fn gave_up_due(&mut self, now: Instant) -> bool {
        let due = !self.gave_up_said
            && self.resets >= MAX_RESETS
            && self.last_reset.is_some_and(|t| now.saturating_duration_since(t) >= RESET_AGAIN);
        self.gave_up_said |= due;
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    fn clock() -> impl Fn(u64) -> Instant {
        let t0 = Instant::now();
        move |s| t0 + Duration::from_secs(s)
    }

    /// Other lights are connected.
    const LIT: Duration = Duration::ZERO;

    /// Play an outage second by second as the light's task would, running each
    /// reset as it comes due. `heard` and `reached` say what happens when.
    /// Returns when the resets ran.
    fn play(secs: u64, heard: impl Fn(u64) -> bool, reached: impl Fn(u64) -> bool) -> Vec<u64> {
        let at = clock();
        let (mut o, mut last, mut resets) = (Outage::default(), None, Vec::new());
        for s in 0..secs {
            o.not_connected(at(s), false);
            if heard(s) {
                last = Some(at(s));
            }
            o.heard(last, HEARD_LATELY);
            if reached(s) {
                o.link_ended(at(s), true);
            }
            if o.reset_due(at(s), HEARD_LATELY, LIT).is_some() {
                o.reset_ran(at(s));
                resets.push(s);
            }
        }
        resets
    }

    #[test]
    fn a_light_that_is_there_and_never_gets_in_is_reset_twice_and_no_more() {
        let resets = play(5 * DAY, |_| true, |_| false);
        assert_eq!(resets, [RESET_AFTER.as_secs(), RESET_AFTER.as_secs() + RESET_AGAIN.as_secs()]);
        // Heard once per slow scan is enough to count as there.
        assert_eq!(play(DAY, |s| s % 68 < 8, |_| false).len(), 2);
    }

    #[test]
    fn in_the_dark_the_resets_come_sooner() {
        // Every light went at once, and all of them can be heard.
        let at = clock();
        let (mut o, mut resets) = (Outage::default(), Vec::new());
        for s in 0..DAY {
            o.not_connected(at(s), false);
            o.heard(Some(at(s)), HEARD_LATELY);
            if let Some(since) = o.reset_due(at(s), HEARD_LATELY, Duration::from_secs(s)) {
                assert_eq!(since, at(0));
                o.reset_ran(at(s));
                resets.push(s);
            }
        }
        assert_eq!(resets, [DARK_RESET_AFTER.as_secs(), (DARK_RESET_AFTER + DARK_RESET_AGAIN).as_secs()]);
        // The others went off a moment ago: this one has been locked out for
        // long enough, but it has not been dark for long enough.
        let mut o = Outage::default();
        o.not_connected(at(0), false);
        o.heard(Some(at(0)), HEARD_LATELY);
        for s in (0..=1199).step_by(60) {
            o.heard(Some(at(s)), HEARD_LATELY);
        }
        assert_eq!(o.reset_due(at(1199), HEARD_LATELY, DARK_RESET_AFTER - Duration::from_secs(1)), None);
        assert_eq!(o.reset_due(at(1199), HEARD_LATELY, DARK_RESET_AFTER), Some(at(0)));
    }

    #[test]
    fn links_that_carry_nothing_do_not_pass_for_reaching_it() {
        // The adapter still hears and connects, and passes no data: a link for
        // half a minute, now and then something that looks like a session, and
        // a few seconds of advertising before the next try.
        let at = clock();
        let run = |alone: bool| {
            let (mut o, mut resets) = (Outage::default(), Vec::new());
            for s in 0..DAY {
                match s % 40 {
                    0..=5 => {
                        o.not_connected(at(s), alone);
                        o.heard(Some(at(s)), HEARD_LATELY);
                        let dark_for = if alone { Duration::from_secs(s) } else { LIT };
                        if o.reset_due(at(s), HEARD_LATELY, dark_for).is_some() {
                            o.reset_ran(at(s));
                            resets.push(s);
                        }
                    }
                    37 if s % 80 == 37 => o.connected(at(s)),
                    37 => o.link_ended(at(s), false),
                    _ => {}
                }
            }
            resets
        };
        let resets = run(true);
        assert_eq!(resets.len(), 2);
        assert!((300..360).contains(&resets[0]), "{resets:?}");
        // While others work, a session is a session.
        assert_eq!(run(false), [0u64; 0]);
    }

    #[test]
    fn a_light_that_is_off_never_costs_the_others_a_reset() {
        assert_eq!(play(5 * DAY, |_| false, |_| false), [0u64; 0], "off from the start");
        // A dying battery: it drops, advertises for a moment, and is gone. The
        // controller's last report of it never moves again.
        assert_eq!(play(DAY, |s| s < 4, |_| false), [0u64; 0]);
        // Or it lasts for ten minutes, or until just before the reset.
        assert_eq!(play(DAY, |s| s < 600, |_| false), [0u64; 0]);
        assert_eq!(play(DAY, |s| s < 890, |_| false), [0u64; 0]);
        // The phone app takes it over after a quarter of an hour, for the day.
        assert_eq!(play(DAY, |s| !(900..80_000).contains(&s), |_| false), [80_000 + RESET_AFTER.as_secs()]);
    }

    #[test]
    fn a_light_that_is_reached_is_never_reset_for() {
        // The TL21C in December: its link came up every half minute or so and
        // died within three seconds, all day long.
        assert_eq!(play(3 * DAY, |_| true, |s| s % 33 == 0), [0u64; 0]);
        // Every 19 minutes is still within reach.
        assert_eq!(play(DAY, |_| true, |s| s % 1140 == 0), [0u64; 0]);
        // If it then stops coming up at all, the clock starts there.
        let resets = play(DAY, |_| true, |s| s < 10_000 && s % 33 == 0);
        assert_eq!(resets[0], 9_999 + 1 + RESET_AFTER.as_secs());
    }

    #[test]
    fn short_sessions_earn_no_more_than_two_resets_a_day() {
        // In for a second every 25 minutes, for a week.
        let at = clock();
        let (mut o, mut resets) = (Outage::default(), 0);
        for s in 0..7 * DAY {
            if s % 1500 == 0 {
                o.connected(at(s));
                continue;
            }
            assert!(!o.not_connected(at(s), false));
            o.heard(Some(at(s)), HEARD_LATELY);
            if o.reset_due(at(s), HEARD_LATELY, LIT).is_some() {
                o.reset_ran(at(s));
                resets += 1;
            }
        }
        assert!((MAX_RESETS..=2 * 7).contains(&resets), "{resets} resets in a week");
    }

    #[test]
    fn a_weak_light_does_not_lose_its_resets_for_ever() {
        // Locked out for three hours on day one, which takes both. After that it
        // is in for eight minutes in every fifteen, never for ten, until day
        // five, when it is locked out for good.
        let at = clock();
        let (mut o, mut resets) = (Outage::default(), Vec::new());
        for s in 0..10 * DAY {
            if (3 * 3600..5 * DAY).contains(&s) && s % 900 < 500 {
                if s % 900 == 0 {
                    o.connected(at(s));
                }
                continue;
            }
            o.not_connected(at(s), false);
            o.heard(Some(at(s)), HEARD_LATELY);
            if o.reset_due(at(s), HEARD_LATELY, LIT).is_some() {
                o.reset_ran(at(s));
                resets.push(s);
            }
        }
        assert_eq!(resets.len(), 4, "{resets:?}");
        let first_heard = 5 * DAY - 900 + 500 + 1;
        assert_eq!(resets[2], first_heard + RESET_AFTER.as_secs());
    }

    #[test]
    fn being_heard_is_measured_against_how_often_there_is_a_scan() {
        for pause in [15, 60, 120, 300, 3600] {
            let round = Duration::from_secs(pause.max(60) + 8);
            let within = heard_within(round);
            let run = |heard: &dyn Fn(u64) -> bool| {
                let at = clock();
                let (mut o, mut last, mut resets) = (Outage::default(), None, 0);
                for s in 0..2 * DAY {
                    o.not_connected(at(s), false);
                    if heard(s) {
                        last = Some(at(s));
                    }
                    o.heard(last, within);
                    if o.reset_due(at(s), within, LIT).is_some() {
                        o.reset_ran(at(s));
                        resets += 1;
                    }
                }
                resets
            };
            // One scan in three misses it; that is still a light that is there.
            let weak = |s: u64| s % round.as_secs() < 8 && (s / round.as_secs()) % 3 != 1;
            assert_eq!(run(&weak), MAX_RESETS, "scans {round:?} apart");
            // Heard for a quarter of an hour, or once, and never again.
            assert_eq!(run(&|s| s < 900), 0, "scans {round:?} apart");
        }
    }

    #[test]
    fn a_session_that_lasts_ends_the_outage() {
        let at = clock();
        let mut o = Outage::default();
        o.not_connected(at(0), false);
        o.heard(Some(at(1)), HEARD_LATELY);
        o.reset_ran(at(1201));
        o.connected(at(1300));
        assert_eq!(o.reset_due(at(9000), HEARD_LATELY, LIT), None, "connected");
        // One second short of lasting: still the same outage.
        let mut short = o;
        assert!(!short.not_connected(at(1300 + 599), false));
        assert_eq!((short.resets(), short.lasted(at(1899))), (1, Duration::from_secs(1899)));
        // Long enough: a new outage, with nothing counted against it.
        assert!(o.not_connected(at(1300 + 600), false));
        assert_eq!((o.resets(), o.lasted(at(1910))), (0, Duration::from_secs(10)));
        o.heard(Some(at(1901)), HEARD_LATELY);
        o.heard(Some(at(3000)), HEARD_LATELY);
        assert_eq!(o.reset_due(at(1901 + 1200), HEARD_LATELY, LIT), None, "it fell silent for a while, so the clock starts again");
    }

    #[test]
    fn a_session_cut_off_by_a_restart_of_the_bridge_still_counts() {
        // The task was aborted mid-session; the next run finds the light gone.
        let at = clock();
        let mut o = Outage::default();
        o.not_connected(at(0), false);
        o.reset_ran(at(10));
        o.connected(at(100));
        assert!(o.not_connected(at(5000), false));
        assert_eq!(o.resets(), 0);
    }

    #[test]
    fn being_told_to_wait_is_news_once() {
        let at = clock();
        let mut o = Outage::default();
        o.not_connected(at(0), false);
        for s in 0..=1200 {
            o.heard(Some(at(s)), HEARD_LATELY);
        }
        assert_eq!(o.reset_due(at(1200), HEARD_LATELY, LIT), Some(at(0)));
        assert!(o.wait_until(at(1300)));
        assert_eq!(o.reset_due(at(1299), HEARD_LATELY, LIT), None);
        assert_eq!(o.reset_due(at(1300), HEARD_LATELY, LIT), Some(at(0)));
        assert!(!o.wait_until(at(1400)));
        o.reset_ran(at(1400));
        assert_eq!(o.reset_due(at(1400) + RESET_AGAIN - Duration::from_secs(1), HEARD_LATELY, LIT), None);
    }

    #[test]
    fn each_thing_worth_saying_is_said_once() {
        let at = clock();
        let count = |o: &mut Outage, f: fn(&mut Outage, Instant) -> bool, secs| (0..secs).filter(|&s| f(o, at(s))).count();
        // Gone and silent.
        let mut o = Outage::default();
        o.not_connected(at(0), false);
        assert!(!o.quiet_due(at(1199)));
        assert_eq!(count(&mut o, Outage::quiet_due, DAY), 1);
        // One that was heard a while ago and then fell silent, too.
        let mut o = Outage::default();
        o.not_connected(at(0), false);
        o.heard(Some(at(600)), HEARD_LATELY);
        assert!(!o.quiet_due(at(1700)));
        assert!(o.quiet_due(at(1800)));
        // Not while it can be heard.
        let mut o = Outage::default();
        o.not_connected(at(0), false);
        for s in 0..5000 {
            o.heard(Some(at(s)), HEARD_LATELY);
            assert!(!o.quiet_due(at(s)));
        }
        // Every reset spent, and the last one has had its time.
        o.reset_ran(at(5000));
        o.reset_ran(at(12_200));
        assert!(!o.gave_up_due(at(12_300)));
        assert_eq!(count(&mut o, Outage::gave_up_due, DAY), 1);
        // Not after "resets are off" has been said already.
        let mut o = Outage::default();
        o.never_reset();
        assert_eq!(count(&mut o, Outage::gave_up_due, DAY), 0);
        assert_eq!(o.reset_due(at(DAY), HEARD_LATELY, LIT), None);
    }
}
