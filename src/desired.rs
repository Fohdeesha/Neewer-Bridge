//! What each light should be showing.
//!
//! Two things decide it: the last state its DMX channels asked for, and the
//! failsafe, which takes over when ArtNet stops. [`Desired`] keeps them apart,
//! and [`Desired::current`] is the one place that puts them together: what it
//! returns is what the light is sent.
//!
//! So the failsafe holds until a packet arrives, whatever else changes the DMX
//! side meanwhile (a second ArtNet input timing out does), and lifting it needs
//! nothing to be sent again.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::config::{FailsafeMode, LightCfg};
use crate::protocol::LightState;

/// The two inputs, and whether a packet has set them in this bridge run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wanted {
    dmx: LightState,
    failsafe: Option<FailsafeMode>,
    live: bool,
}

impl Wanted {
    /// Where a light starts before any ArtNet has arrived: a warm white at
    /// half brightness, or left alone with `power_on_connect = false`.
    pub fn baseline(light: &LightCfg) -> Self {
        Self {
            dmx: LightState {
                power: light.power_on_connect,
                seed: !light.power_on_connect,
                ..LightState::default()
            },
            failsafe: None,
            live: false,
        }
    }

    /// The state to send.
    pub fn state(&self) -> LightState {
        match self.failsafe {
            None | Some(FailsafeMode::Hold) => self.dmx,
            Some(FailsafeMode::Blackout) => LightState { brightness: 0, ..self.dmx },
            Some(FailsafeMode::PowerOff) => LightState { power: false, ..self.dmx },
        }
    }
}

/// One light's [`Wanted`], shared by the ArtNet side, the failsafe and the
/// light's own task.
#[derive(Debug)]
pub struct Desired(Mutex<Wanted>);

impl Desired {
    /// Start where `wanted` left off. It counts as not live until a packet
    /// arrives, however fresh it was when it was kept.
    pub fn starting_at(wanted: Wanted) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Wanted { live: false, ..wanted })))
    }

    fn lock(&self) -> MutexGuard<'_, Wanted> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A packet asked for `state`. Ends the failsafe.
    pub fn from_packet(&self, state: LightState) {
        *self.lock() = Wanted { dmx: state, failsafe: None, live: true };
    }

    /// The DMX side changed without a packet. The failsafe, if on, stays on.
    pub fn without_packet(&self, state: LightState) {
        self.lock().dmx = state;
    }

    /// The failsafe takes over, until the next packet.
    pub fn fail_safe(&self, mode: FailsafeMode) {
        self.lock().failsafe = Some(mode);
    }

    /// Take the failsafe back.
    pub fn resume(&self) {
        self.lock().failsafe = None;
    }

    /// The state the light should be sent now, failsafe included.
    pub fn current(&self) -> LightState {
        self.lock().state()
    }

    /// Whether a packet has set the state in this run. Until then it is only
    /// where the light started.
    pub fn is_live(&self) -> bool {
        self.lock().live
    }

    /// Everything, to carry into the next run.
    pub fn wanted(&self) -> Wanted {
        *self.lock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit() -> LightState {
        LightState { brightness: 80, power: true, ..LightState::default() }
    }

    fn light(power_on_connect: bool) -> LightCfg {
        LightCfg {
            mac: "AA:BB:CC:DD:EE:01".into(),
            name: None,
            driver: "auto".into(),
            profile: "rgb".into(),
            universe: 0,
            address: 1,
            power_on_connect,
            cct_min: 32,
            cct_max: 56,
            cmd_type: 2,
        }
    }

    #[test]
    fn the_failsafe_overrides_without_forgetting() {
        let d = Desired::starting_at(Wanted::baseline(&light(true)));
        d.from_packet(lit());
        assert_eq!(d.current(), lit());
        d.fail_safe(FailsafeMode::Blackout);
        assert_eq!(d.current(), LightState { brightness: 0, ..lit() }, "dark, but still powered");
        d.fail_safe(FailsafeMode::PowerOff);
        assert_eq!(d.current(), LightState { power: false, ..lit() }, "off, brightness untouched");
        // Lifted by the next packet, whatever it carries.
        d.from_packet(lit());
        assert_eq!(d.current(), lit());
    }

    #[test]
    fn only_a_packet_ends_the_failsafe() {
        // A dead input timing out changes what DMX asks for. The lights stay
        // dark all the same.
        let d = Desired::starting_at(Wanted::baseline(&light(true)));
        d.from_packet(lit());
        d.fail_safe(FailsafeMode::Blackout);
        d.without_packet(LightState { brightness: 40, ..lit() });
        assert_eq!(d.current().brightness, 0);
        // With no failsafe on, it shows at once.
        let d = Desired::starting_at(Wanted::baseline(&light(true)));
        d.from_packet(lit());
        d.without_packet(LightState { brightness: 40, ..lit() });
        assert_eq!(d.current().brightness, 40);
    }

    #[test]
    fn a_light_told_to_be_left_alone_stays_alone_through_a_failsafe() {
        let d = Desired::starting_at(Wanted::baseline(&light(false)));
        for mode in [FailsafeMode::Blackout, FailsafeMode::PowerOff] {
            d.fail_safe(mode);
            let s = d.current();
            assert!(s.seed && !s.power, "{mode}: still passive");
        }
        assert!(!Wanted::baseline(&light(true)).state().seed);
        assert!(Wanted::baseline(&light(true)).state().power);
    }

    #[test]
    fn the_next_run_starts_where_this_one_stopped_but_not_live() {
        let d = Desired::starting_at(Wanted::baseline(&light(true)));
        assert!(!d.is_live(), "nothing has arrived yet");
        d.from_packet(lit());
        assert!(d.is_live());
        d.fail_safe(FailsafeMode::Blackout);
        let next = Desired::starting_at(d.wanted());
        assert_eq!(next.current().brightness, 0, "a dark light comes back dark");
        assert!(!next.is_live());
        next.from_packet(lit());
        assert_eq!(next.current(), lit());
    }
}
