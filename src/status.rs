//! What the bridge knows about itself and its lights right now, for the web
//! page (`web`). The rest of the bridge reports into one [`Status`] as things
//! happen; nothing in here drives a light or decides anything.
//!
//! One `Status` lives as long as the process, across the bridge's in-process
//! restarts, so the last 24 hours survive a restart that only applied a config
//! change. All of it is in memory: a fresh process starts with an empty
//! history, and time the bridge was not watching is reported as unknown, never
//! as "disconnected".
//!
//! Times are kept as [`Instant`]s and turned into wall-clock seconds only when
//! read, so a clock that is set after boot (a Pi without a battery) does not
//! scramble the history.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::config::{normalize_mac, LightCfg};
use crate::desired::Desired;
use crate::firmware::Progress;
use crate::hci::Heard;
use crate::models::{Catalog, Shape};
use crate::profile::Profile;
use crate::protocol::{LightState, Mode};
use crate::recovery::{Problem, ResetRecord, SharedHistory, Step};

/// One step of the 24-hour history strip.
pub const BIN: Duration = Duration::from_secs(15 * 60);
/// How many of them the strip shows: 24 hours.
pub const BINS: usize = 96;
/// How far back signal readings, resets and packet senders are kept.
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Drops within [`FLAP_WINDOW`] that make a light one that "keeps dropping".
pub const FLAP_DROPS: usize = 3;
pub const FLAP_WINDOW: Duration = Duration::from_secs(3600);
/// A light that has held its link this long is no longer one that keeps dropping.
pub const FLAP_CLEARS: Duration = Duration::from_secs(600);
/// A light heard this recently is there: it is being connected to, not missing.
pub const HEARD_RECENTLY: Duration = Duration::from_secs(180);
/// How long after a start a light may still simply not have been found yet.
const FIRST_LOOK: Duration = Duration::from_secs(30);
/// Art-Net counts as arriving while a packet came in this recently. A source
/// repeats an unchanging universe about every 4 s at the slowest.
pub const ARTNET_FRESH: Duration = Duration::from_secs(10);

/// Entries kept in the event log.
const LOG_LEN: usize = 200;
/// Repeats of an event within this time are counted on the first one's line.
const LOG_MERGE: Duration = Duration::from_secs(3600);
/// Signal readings kept per light, and the least time between two readings
/// taken while it stays connected (one per connect is always kept).
const SIGNALS: usize = 1000;
const SIGNAL_EVERY: Duration = Duration::from_secs(300);
/// Different Art-Net senders remembered.
const SENDERS: usize = 8;

/// How long after an update has gone through its light is still said to be
/// restarting. Some stay off until somebody switches them on.
const RESTARTING_FOR: Duration = Duration::from_secs(120);

/// Major, minor, patch.
pub type Version = (u8, u8, u8);

/// How an event reads in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    Plain,
    Warn,
    Bad,
}

/// What a light is doing, in the words the page shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LightWord {
    Connected,
    /// The link comes up and goes again, whatever it is doing this second.
    Dropping,
    /// Heard, or not looked for long enough to say; the bridge is working on it.
    Connecting,
    /// Nothing heard from it: switched off, flat, or out of range.
    NotHeard,
    /// The system's record of it is stuck; the bridge is waiting for that to clear.
    Stuck,
    /// The bridge has no Bluetooth to look for it with.
    NoBluetooth,
    /// It is being sent new firmware, or restarting with it.
    Updating,
}

/// What the bridge as a whole is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Running,
    /// Taken down on request, coming straight back.
    Restarting,
    /// It failed and is waiting to try again.
    Failed(String),
    /// No Bluetooth adapter to run on.
    NoAdapter,
}

/// The last firmware update of a light, while the process runs.
#[derive(Debug, Clone)]
struct Update {
    file: String,
    from: Option<Version>,
    to: Version,
    began: Instant,
    /// Since when it is at this stage.
    since: Instant,
    stage: Stage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Stage {
    Sending(Progress),
    /// It has all of it, and is installing it and starting again.
    Restarting,
    /// It is back.
    Done,
    /// It is on its old firmware, and why.
    Failed(String),
}

impl Update {
    fn is_sending(&self) -> bool {
        matches!(self.stage, Stage::Sending(_))
    }

    fn at(&mut self, stage: Stage, now: Instant) {
        self.stage = stage;
        self.since = now;
    }

    /// Seconds left, once there is enough to go by. Pure.
    fn left(&self, now: Instant) -> Option<u64> {
        let Stage::Sending(p) = &self.stage else { return None };
        let took = now.saturating_duration_since(self.began).as_secs_f64();
        (p.sent * 50 >= p.size && took >= 5.0).then(|| (took * (p.size - p.sent) as f64 / p.sent as f64).ceil() as u64)
    }
}

/// `0.1.4`
pub fn version_text((major, minor, patch): Version) -> String {
    format!("{major}.{minor}.{patch}")
}

/// Which light, as the config has it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Info {
    mac: String,
    label: String,
    name: String,
    universe: u16,
    address: u16,
    profile: Profile,
    cct: (u8, u8),
}

/// Connected time and drops, in [`BIN`]-long steps counted from one origin.
#[derive(Debug, Default)]
struct Timeline {
    /// `(step number, what happened in it)`, oldest first, at most
    /// [`BINS`] + 1 of them. Steps nothing was recorded for are absent.
    bins: VecDeque<(u64, Bin)>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Bin {
    known: Duration,
    up: Duration,
    drops: u32,
    /// The light was heard from in this step, connected or not.
    heard: bool,
}

impl Timeline {
    fn bin(&mut self, step: u64) -> &mut Bin {
        if self.bins.back().is_none_or(|(s, _)| *s < step) {
            self.bins.push_back((step, Bin::default()));
            while self.bins.front().is_some_and(|(s, _)| *s + (BINS as u64) < step) {
                self.bins.pop_front();
            }
        }
        // `step` is the newest one, or (never in practice) an older one that is
        // still kept; an unknown older one is charged to the newest.
        let at = self.bins.iter().rposition(|(s, _)| *s == step).unwrap_or(self.bins.len() - 1);
        &mut self.bins[at].1
    }

    /// The light was (`up`) or was not connected from `from` to `to`, both
    /// measured from the origin.
    fn span(&mut self, from: Duration, to: Duration, up: bool) {
        // Nothing older than the strip can show: skip straight to it.
        let mut from = from.max(to.saturating_sub(BIN * (BINS as u32 + 1)));
        while from < to {
            let step = from.as_secs() / BIN.as_secs();
            let end = Duration::from_secs((step + 1) * BIN.as_secs()).min(to);
            let bin = self.bin(step);
            bin.known += end - from;
            if up {
                bin.up += end - from;
            }
            from = end;
        }
    }

    fn drop_at(&mut self, at: Duration) {
        self.bin(at.as_secs() / BIN.as_secs()).drops += 1;
    }

    fn heard_at(&mut self, at: Duration) {
        self.bin(at.as_secs() / BIN.as_secs()).heard = true;
    }

    /// Per step, oldest first and the current one last: the share of it the
    /// light was connected in percent, [`AWAY`] if it was not there at all, or
    /// `None` for a step nothing is known of.
    fn strip(&self, now: Duration) -> Vec<Option<i8>> {
        let last = now.as_secs() / BIN.as_secs();
        let mut out = vec![None; BINS];
        for (step, bin) in &self.bins {
            let ago = last.saturating_sub(*step) as usize;
            if ago < BINS && !bin.known.is_zero() {
                let away = bin.up.is_zero() && !bin.heard;
                out[BINS - 1 - ago] = Some(if away { AWAY } else { percent(bin.up, bin.known) });
            }
        }
        out
    }

    /// Drops, and the share of the known time connected, over the strip.
    fn totals(&self, now: Duration) -> (u32, Option<f32>) {
        let last = now.as_secs() / BIN.as_secs();
        let (mut drops, mut up, mut known) = (0u32, Duration::ZERO, Duration::ZERO);
        for (step, bin) in &self.bins {
            if last.saturating_sub(*step) < BINS as u64 {
                drops += bin.drops;
                up += bin.up;
                known += bin.known;
            }
        }
        let share = (!known.is_zero()).then(|| {
            let p = up.as_secs_f32() / known.as_secs_f32() * 100.0;
            (p * 10.0).round() / 10.0
        });
        (drops, share)
    }
}

/// In a strip: switched off or out of reach, not a word from it. That is not a
/// link that keeps failing, and must not look like one.
pub const AWAY: i8 = -1;

/// `part` of `whole`, 0 to 100. Only a step that was connected throughout reads
/// 100, and only one that never was reads 0, so a short drop still shows.
fn percent(part: Duration, whole: Duration) -> i8 {
    if part >= whole {
        return 100;
    }
    if part.is_zero() {
        return 0;
    }
    ((part.as_secs_f64() / whole.as_secs_f64() * 100.0).round() as i8).clamp(1, 99)
}

/// Everything known about one light.
struct Light {
    info: Info,
    /// The name it advertises, once it has been seen.
    ble_name: String,
    connected: bool,
    parked: bool,
    /// When `connected` last changed; `None` for a light that has not been
    /// connected since the process started.
    since: Option<Instant>,
    /// When its last session ended.
    up_until: Option<Instant>,
    /// Up to when `timeline` is filled in.
    counted_to: Instant,
    timeline: Timeline,
    /// Its last session was ended by a Bluetooth reset.
    reset_away: bool,
    /// Recent drops that were the light's own (not a reset's), for "keeps dropping".
    own_drops: VecDeque<Instant>,
    /// When it was last found by a scan, or was connected.
    seen: Option<Instant>,
    /// Since when it has been looked for. A restart for a changed config does not
    /// start that over: a light that is away is still away.
    looked_since: Option<Instant>,
    signal: Option<i16>,
    signals: VecDeque<(Instant, i16)>,
    battery: Option<u8>,
    external_power: bool,
    temperature: Option<i16>,
    firmware: Option<Version>,
    update: Option<Update>,
    /// The last state written to it in this session.
    sent: Option<LightState>,
    /// What it should be showing, and the DMX values that came from.
    desired: Option<Arc<Desired>>,
    dmx: Vec<u8>,
}

impl Light {
    fn new(info: Info, now: Instant) -> Self {
        Self {
            info,
            ble_name: String::new(),
            connected: false,
            parked: false,
            since: None,
            up_until: None,
            counted_to: now,
            timeline: Timeline::default(),
            reset_away: false,
            own_drops: VecDeque::new(),
            seen: None,
            looked_since: None,
            signal: None,
            signals: VecDeque::new(),
            battery: None,
            external_power: false,
            temperature: None,
            firmware: None,
            update: None,
            sent: None,
            desired: None,
            dmx: Vec::new(),
        }
    }

    /// Bring the timeline up to `now`. `watching` is whether the bridge was in
    /// a position to know (it was running); if not, the time stays unknown.
    fn count(&mut self, origin: Instant, now: Instant, watching: bool) {
        if watching && now > self.counted_to {
            self.timeline.span(
                self.counted_to.saturating_duration_since(origin),
                now.saturating_duration_since(origin),
                self.connected,
            );
        }
        self.counted_to = self.counted_to.max(now);
    }

    fn set_connected(&mut self, up: bool, now: Instant) {
        if self.connected == up {
            return;
        }
        if self.connected {
            self.up_until = Some(now);
        }
        self.connected = up;
        self.since = Some(now);
    }

    /// Whether its link keeps going away. A light that has now held it for
    /// [`FLAP_CLEARS`] is over it.
    fn flapping(&self, now: Instant) -> bool {
        let recent = self.own_drops.iter().filter(|t| now.saturating_duration_since(**t) < FLAP_WINDOW).count();
        let held = self.connected && self.since.is_some_and(|t| now.saturating_duration_since(t) >= FLAP_CLEARS);
        recent >= FLAP_DROPS && !held
    }

    fn word(&self, heard: Option<Instant>, running_since: Option<Instant>, now: Instant) -> LightWord {
        if running_since.is_none() {
            return LightWord::NoBluetooth;
        }
        if self.parked {
            return LightWord::Stuck;
        }
        if self.update.as_ref().is_some_and(|u| {
            u.is_sending() || (u.stage == Stage::Restarting && now.saturating_duration_since(u.since) < RESTARTING_FOR)
        }) {
            return LightWord::Updating;
        }
        if self.flapping(now) {
            return LightWord::Dropping;
        }
        if self.connected {
            return LightWord::Connected;
        }
        let recently = heard.is_some_and(|t| now.saturating_duration_since(t) < HEARD_RECENTLY);
        if recently || self.looked_since.is_none_or(|t| now.saturating_duration_since(t) < FIRST_LOOK) {
            LightWord::Connecting
        } else {
            LightWord::NotHeard
        }
    }

    fn note_signal(&mut self, dbm: i16, now: Instant, at_connect: bool) {
        self.signal = Some(dbm);
        let due = self.signals.back().is_none_or(|(t, _)| now.saturating_duration_since(*t) >= SIGNAL_EVERY);
        if at_connect || due {
            self.signals.push_back((now, dbm));
        }
        while self.signals.len() > SIGNALS
            || self.signals.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > DAY)
        {
            self.signals.pop_front();
        }
    }

    /// The model, from the name it advertises, else from the name it was given.
    fn model(&self) -> Option<&'static crate::models::Model> {
        let catalog = Catalog::builtin();
        catalog.identify(&self.ble_name).or_else(|| catalog.identify(&self.info.name))
    }
}

struct Entry {
    first: Instant,
    last: Instant,
    count: u32,
    tone: Tone,
    subject: String,
    /// What kind of event it is; two of one kind may share a line.
    kind: &'static str,
    text: String,
}

struct Inner {
    lights: Vec<Light>,
    log: VecDeque<Entry>,
    phase: Phase,
    /// Since when the bridge has been running on an adapter.
    running_since: Option<Instant>,
    adapter: Option<(String, String)>,
    /// Up to when the resets are in the log.
    resets_logged: Option<Instant>,
    /// Who has been sending Art-Net, newest last.
    senders: VecDeque<(String, Instant)>,
    artnet_last: Option<Instant>,
    /// It has been said in the log that Art-Net stopped.
    artnet_silent: bool,
    stalled: bool,
    discovery_stuck: bool,
    heard: Option<Arc<Heard>>,
    ticked: Instant,
}

impl Inner {
    /// When the light was last heard advertising. Off Linux, and where the
    /// controller's reports cannot be read, a scan finding it has to do.
    fn heard_adv(&self, l: &Light) -> Option<Instant> {
        match self.heard.as_ref().filter(|h| h.listening()) {
            Some(h) => crate::config::parse_mac(&l.info.mac).ok().and_then(|m| h.last(m)),
            None => l.seen,
        }
    }

    /// How strongly it was heard then, if that is not long ago.
    fn heard_signal(&self, l: &Light, now: Instant) -> Option<(Instant, i16)> {
        let mac = crate::config::parse_mac(&l.info.mac).ok()?;
        self.heard.as_ref()?.signal(mac).filter(|(t, _)| now.saturating_duration_since(*t) < HEARD_RECENTLY)
    }
}

/// See the module docs.
pub struct Status {
    origin: Instant,
    inner: Mutex<Inner>,
    /// How many pages are open.
    watchers: Arc<AtomicUsize>,
    /// Every Bluetooth reset of the last day.
    resets: SharedHistory,
}

/// Held while somebody has the page open (see [`Status::watched`]).
pub struct Watching(Arc<AtomicUsize>);

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// How long after a Bluetooth reset began a light losing its link is put down
/// to the reset.
const RESET_BLAME: Duration = Duration::from_secs(30);

/// A light back within this long of the reset that dropped it is what a reset
/// is supposed to look like, and no news.
const RESET_RETURN: Duration = Duration::from_secs(120);

impl Default for Status {
    fn default() -> Self {
        Self::new(Instant::now(), SharedHistory::default())
    }
}

impl Status {
    pub fn new(now: Instant, resets: SharedHistory) -> Self {
        Self {
            resets,
            origin: now,
            watchers: Arc::default(),
            inner: Mutex::new(Inner {
                lights: Vec::new(),
                log: VecDeque::new(),
                phase: Phase::Starting,
                running_since: None,
                adapter: None,
                resets_logged: None,
                senders: VecDeque::new(),
                artnet_last: None,
                artnet_silent: false,
                stalled: false,
                discovery_stuck: false,
                heard: None,
                ticked: now,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Run `f` on the light with this MAC, if it is configured.
    fn light(&self, mac: &str, f: impl FnOnce(&mut Light, bool)) {
        let mac = normalize_mac(mac);
        let mut inner = self.lock();
        let watching = inner.running_since.is_some();
        if let Some(l) = inner.lights.iter_mut().find(|l| l.info.mac == mac) {
            f(l, watching);
        }
    }

    /// The configured lights, with the label each logs under. A light that was
    /// here before keeps its history; one that is gone is forgotten.
    pub fn set_lights(&self, lights: &[(LightCfg, String)], now: Instant) {
        let mut inner = self.lock();
        let mut old: HashMap<String, Light> =
            inner.lights.drain(..).map(|l| (l.info.mac.clone(), l)).collect();
        for (cfg, label) in lights {
            let info = Info {
                mac: normalize_mac(&cfg.mac),
                label: label.clone(),
                name: cfg.name.clone().unwrap_or_default(),
                universe: cfg.universe,
                address: cfg.address,
                profile: Profile::parse(&cfg.profile).unwrap_or(Profile::Rgb),
                cct: (cfg.cct_min, cfg.cct_max),
            };
            let light = match old.remove(&info.mac) {
                Some(mut l) => {
                    if (l.info.address, l.info.universe, l.info.profile) != (info.address, info.universe, info.profile) {
                        l.dmx.clear();
                    }
                    l.info = info;
                    l
                }
                None => Light::new(info, now),
            };
            inner.lights.push(light);
        }
    }

    /// What the light should be showing from now on.
    pub fn set_desired(&self, mac: &str, desired: Arc<Desired>) {
        self.light(mac, |l, _| l.desired = Some(desired));
    }

    /// Where the controller's own advertising reports are noted.
    pub fn set_heard(&self, heard: Option<Arc<Heard>>) {
        self.lock().heard = heard;
    }

    /// The bridge has entered `phase`. Leaving [`Phase::Running`] ends every
    /// session without counting it as a drop.
    pub fn set_phase(&self, phase: Phase, now: Instant) {
        let mut inner = self.lock();
        let running = phase == Phase::Running;
        let was = inner.running_since.is_some();
        for l in &mut inner.lights {
            l.count(self.origin, now, was);
            if !running {
                l.set_connected(false, now);
                l.parked = false;
                l.sent = None;
                if let Some(u) = l.update.as_mut().filter(|u| u.is_sending()) {
                    u.at(Stage::Failed("the bridge was restarted".into()), now);
                }
            }
            match phase {
                Phase::Running => {
                    l.looked_since.get_or_insert(now);
                }
                Phase::Restarting => {}
                _ => l.looked_since = None,
            }
        }
        inner.running_since = match (running, inner.running_since) {
            (true, held) => held.or(Some(now)),
            (false, _) => None,
        };
        if !running {
            inner.stalled = false;
            inner.discovery_stuck = false;
        }
        inner.phase = phase;
    }

    /// Bring the history up to date. The bridge calls this every few seconds, so
    /// what was heard is noted whether or not anyone has the page open.
    pub fn tick(&self, now: Instant) {
        self.log_resets();
        let mut inner = self.lock();
        let watching = inner.running_since.is_some();
        let before = std::mem::replace(&mut inner.ticked, now);
        let heard: Vec<_> = inner
            .lights
            .iter()
            .map(|l| (inner.heard_adv(l).is_some_and(|t| t >= before), inner.heard_signal(l, now)))
            .collect();
        for (l, (heard, signal)) in inner.lights.iter_mut().zip(heard) {
            l.count(self.origin, now, watching);
            if let Some((at, dbm)) = signal.filter(|(at, _)| !l.connected && *at >= before) {
                l.note_signal(dbm, at, false);
            }
            if heard && watching {
                l.timeline.heard_at(now.saturating_duration_since(self.origin));
            }
        }
        let silent = inner.artnet_last.is_some_and(|t| now.saturating_duration_since(t) >= ARTNET_FRESH);
        let news = watching && silent != inner.artnet_silent;
        if news {
            inner.artnet_silent = silent;
        }
        drop(inner);
        if news && silent {
            self.event(Tone::Warn, "art-net", "silent", "stopped arriving", now);
        } else if news {
            self.event(Tone::Plain, "art-net", "back", "arriving again", now);
        }
    }

    /// The adapter in use: its system id and what the system calls it.
    pub fn set_adapter(&self, id: &str, name: &str) {
        self.lock().adapter = Some((id.to_string(), name.to_string()));
    }

    /// The controller checks' verdicts.
    pub fn set_health(&self, stalled: bool, discovery_stuck: bool) {
        let mut inner = self.lock();
        inner.stalled = stalled;
        inner.discovery_stuck = discovery_stuck;
    }

    /// A scan found the light.
    pub fn found(&self, mac: &str, ble_name: &str, now: Instant) {
        self.light(mac, |l, _| {
            l.seen = Some(now);
            if !ble_name.is_empty() {
                l.ble_name = ble_name.to_string();
            }
        });
    }

    /// The light has a live session.
    pub fn connected(&self, mac: &str, signal: Option<i16>, now: Instant) {
        self.log_resets();
        let mut said = None;
        let heard = {
            let inner = self.lock();
            let mac = normalize_mac(mac);
            inner.lights.iter().find(|l| l.info.mac == mac).and_then(|l| inner.heard_signal(l, now))
        };
        self.light(mac, |l, watching| {
            l.count(self.origin, now, watching);
            l.set_connected(true, now);
            l.parked = false;
            l.seen = Some(now);
            l.sent = None;
            if let Some(u) = l.update.as_mut().filter(|u| u.stage == Stage::Restarting) {
                u.at(Stage::Done, now);
            }
            // Until its link has been measured, what it was last heard at.
            l.signal = None;
            if let Some(dbm) = signal.or(heard.map(|(_, dbm)| dbm)) {
                l.note_signal(dbm, now, true);
            }
            // A light that keeps dropping has one line that says so, and a reset
            // has its own: every return as well would only bury the rest.
            let expected = std::mem::take(&mut l.reset_away)
                && l.up_until.is_some_and(|t| now.saturating_duration_since(t) < RESET_RETURN);
            if !l.flapping(now) && !expected {
                said = Some(l.info.label.clone());
            }
        });
        if let Some(label) = said {
            self.event(Tone::Plain, &label, "connected", "connected", now);
        }
    }

    /// The light's session ended by itself.
    pub fn dropped(&self, mac: &str, now: Instant) {
        self.log_resets();
        let reset = self.resets.recent().last().is_some_and(|r| now.saturating_duration_since(r.at) < RESET_BLAME);
        let mut said = None;
        self.light(mac, |l, watching| {
            if !l.connected {
                return;
            }
            l.count(self.origin, now, watching);
            let lasted = l.since.map(|t| now.saturating_duration_since(t)).unwrap_or_default();
            l.set_connected(false, now);
            l.seen = Some(now);
            l.sent = None;
            l.timeline.drop_at(now.saturating_duration_since(self.origin));
            l.timeline.heard_at(now.saturating_duration_since(self.origin));
            l.reset_away = reset;
            if !reset {
                l.own_drops.push_back(now);
                while l.own_drops.len() > 64 {
                    l.own_drops.pop_front();
                }
                said = Some((l.info.label.clone(), format!("dropped after {}", ago(lasted))));
            }
        });
        if let Some((label, text)) = said {
            self.event(Tone::Warn, &label, "dropped", &text, now);
        }
    }

    /// The light's session was ended on purpose (the page's reconnect).
    pub fn hung_up(&self, mac: &str, now: Instant) {
        self.light(mac, |l, watching| {
            l.count(self.origin, now, watching);
            l.set_connected(false, now);
            l.seen = Some(now);
            l.sent = None;
        });
    }

    /// A connection attempt failed.
    pub fn no_answer(&self, mac: &str, now: Instant) {
        let mut label = None;
        self.light(mac, |l, _| {
            if !l.flapping(now) {
                label = Some(l.info.label.clone());
            }
        });
        if let Some(label) = label {
            self.event(Tone::Warn, &label, "no answer", "no answer, retrying", now);
        }
    }

    /// The light is (or no longer is) waiting for a stuck system record to clear.
    pub fn parked(&self, mac: &str, parked: bool, now: Instant) {
        let mut label = None;
        self.light(mac, |l, _| {
            if parked && !l.parked {
                label = Some(l.info.label.clone());
            }
            l.parked = parked;
        });
        if let Some(label) = label {
            self.event(Tone::Bad, &label, "stuck", "stuck, waiting for Bluetooth to let go of it", now);
        }
    }

    /// The signal of a connected light.
    pub fn signal(&self, mac: &str, dbm: i16, now: Instant) {
        self.light(mac, |l, _| {
            if l.connected {
                l.note_signal(dbm, now, false);
            }
        });
    }

    /// `state` has been written to the light.
    pub fn sent(&self, mac: &str, state: LightState) {
        self.light(mac, |l, _| l.sent = Some(state));
    }

    /// The DMX values the light was last given.
    pub fn dmx(&self, mac: &str, slice: &[u8]) {
        self.light(mac, |l, _| {
            if l.dmx != slice {
                l.dmx.clear();
                l.dmx.extend_from_slice(slice);
            }
        });
    }

    pub fn battery(&self, mac: &str, percent: u8) {
        self.light(mac, |l, _| {
            l.battery = Some(percent);
            l.external_power = false;
        });
    }

    pub fn external_power(&self, mac: &str) {
        self.light(mac, |l, _| {
            l.external_power = true;
        });
    }

    pub fn temperature(&self, mac: &str, celsius: i16) {
        self.light(mac, |l, _| l.temperature = Some(celsius));
    }

    pub fn firmware(&self, mac: &str, version: Version, now: Instant) {
        let mut said = None;
        self.light(mac, |l, _| {
            l.firmware = Some(version);
            // The first word after an update says whether it took.
            let Some(u) = l.update.as_mut().filter(|u| u.stage == Stage::Done && u.to != version) else { return };
            let why = format!("it still runs {}", version_text(version));
            u.at(Stage::Failed(why.clone()), now);
            said = Some((l.info.label.clone(), why));
        });
        if let Some((label, why)) = said {
            self.event(Tone::Bad, &label, "update", &format!("update failed: {why}"), now);
        }
    }

    /// The light is about to be sent new firmware.
    pub fn update_begins(&self, mac: &str, file: &str, to: Version, size: usize, now: Instant) {
        let mut label = None;
        self.light(mac, |l, _| {
            let stage = Stage::Sending(Progress { sent: 0, size, resends: 0 });
            l.update = Some(Update { file: file.to_string(), from: l.firmware, to, began: now, since: now, stage });
            label = Some(l.info.label.clone());
        });
        if let Some(label) = label {
            self.event(Tone::Plain, &label, "update", &format!("sending firmware {}", version_text(to)), now);
        }
    }

    pub fn update_progress(&self, mac: &str, progress: Progress) {
        self.light(mac, |l, _| {
            if let Some(u) = l.update.as_mut().filter(|u| u.is_sending()) {
                u.stage = Stage::Sending(progress);
            }
        });
    }

    /// The light has all of it (`Ok`), or keeps its old firmware (why).
    pub fn update_ends(&self, mac: &str, how: Result<(), &str>, now: Instant) {
        let mut said = None;
        self.light(mac, |l, _| {
            let Some(u) = l.update.as_mut().filter(|u| u.is_sending()) else { return };
            let (tone, text) = match how {
                Ok(()) => (Tone::Plain, format!("firmware {} sent, restarting", version_text(u.to))),
                Err(why) => (Tone::Bad, format!("update failed: {why}")),
            };
            u.at(how.map_or_else(|why| Stage::Failed(why.to_string()), |()| Stage::Restarting), now);
            said = Some((l.info.label.clone(), tone, text));
        });
        if let Some((label, tone, text)) = said {
            self.event(tone, &label, "update", &text, now);
        }
    }

    /// The light that is being sent new firmware right now, if one is.
    pub fn updating(&self) -> Option<String> {
        let inner = self.lock();
        inner.lights.iter().find(|l| l.update.as_ref().is_some_and(Update::is_sending)).map(|l| l.info.label.clone())
    }

    /// What the light advertises, the firmware it says it runs, and its signal.
    pub fn identity(&self, mac: &str) -> Option<(String, Option<Version>, Option<i16>)> {
        let mut is = None;
        self.light(mac, |l, _| is = Some((l.ble_name.clone(), l.firmware, l.signal)));
        is
    }

    /// How long this light has been connected.
    pub fn connected_for(&self, mac: &str, now: Instant) -> Option<Duration> {
        let mut held = None;
        self.light(mac, |l, _| held = l.since.filter(|_| l.connected).map(|t| now.saturating_duration_since(t)));
        held
    }

    /// Art-Net for a universe a light is on arrived from `from`.
    pub fn artnet(&self, from: std::net::IpAddr, now: Instant) {
        let mut inner = self.lock();
        inner.artnet_last = Some(now);
        // The usual case: the sender of the last packet again.
        let text = from.to_canonical().to_string();
        if let Some((last, at)) = inner.senders.back_mut() {
            if *last == text {
                *at = now;
                return;
            }
        }
        inner.senders.retain(|(s, _)| *s != text);
        inner.senders.push_back((text, now));
        while inner.senders.len() > SENDERS {
            inner.senders.pop_front();
        }
    }

    /// Put the resets that have begun since the last look in the log.
    fn log_resets(&self) {
        let recent = self.resets.recent();
        let Some(newest) = recent.last().map(|r| r.at) else { return };
        let before = self.lock().resets_logged.replace(newest);
        for r in recent.iter().filter(|r| before.is_none_or(|t| r.at > t)) {
            self.event(Tone::Bad, "bluetooth", "reset", &reset_text(r), r.at);
        }
    }

    /// Add a line to the event log. One of the same `kind` about the same
    /// subject within the hour is counted on the line that is there, which
    /// moves to the end.
    pub fn event(&self, tone: Tone, subject: &str, kind: &'static str, text: &str, now: Instant) {
        let mut inner = self.lock();
        // Only repeats of trouble are merged: every "connected" is news.
        let merged = (tone == Tone::Warn)
            .then(|| {
                inner.log.iter().rposition(|e| {
                    e.kind == kind && e.subject == subject && now.saturating_duration_since(e.first) < LOG_MERGE
                })
            })
            .flatten()
            .and_then(|at| inner.log.remove(at));
        let entry = match merged {
            Some(mut e) => {
                e.count += 1;
                e.last = now;
                e.text = text.to_string();
                e
            }
            None => Entry {
                first: now,
                last: now,
                count: 1,
                tone,
                subject: subject.to_string(),
                kind,
                text: text.to_string(),
            },
        };
        inner.log.push_back(entry);
        while inner.log.len() > LOG_LEN {
            inner.log.pop_front();
        }
    }

    /// Somebody is looking, until what this returns is dropped.
    pub fn watch_closely(&self) -> Watching {
        self.watchers.fetch_add(1, Ordering::Relaxed);
        Watching(self.watchers.clone())
    }

    /// Whether anybody has the page open: then the signal strengths are read
    /// every few seconds instead of every few minutes.
    pub fn watched(&self) -> bool {
        self.watchers.load(Ordering::Relaxed) > 0
    }

    /// The configured lights that have a live session.
    pub fn connected_lights(&self) -> Vec<String> {
        self.lock().lights.iter().filter(|l| l.connected).map(|l| l.info.mac.clone()).collect()
    }

    /// What this light is called, if it is configured.
    pub fn label(&self, mac: &str) -> Option<String> {
        let mut label = None;
        self.light(mac, |l, _| label = Some(l.info.label.clone()));
        label
    }

    /// Whether this light has a live session.
    pub fn is_connected(&self, mac: &str) -> bool {
        let mut up = false;
        self.light(mac, |l, _| up = l.connected);
        up
    }

    /// Whether the bridge is running on an adapter.
    pub fn is_running(&self) -> bool {
        self.lock().running_since.is_some()
    }

    /// Everything the page shows, as of `now`.
    pub fn snapshot(&self, now: Instant, wall: SystemTime) -> Snapshot {
        self.log_resets();
        let resets = self.resets.recent();
        let mut inner = self.lock();
        let inner = &mut *inner;
        let clock = Clock { now, wall: wall.duration_since(UNIX_EPOCH).unwrap_or_default() };
        let watching = inner.running_since.is_some();
        let since_origin = now.saturating_duration_since(self.origin);
        let mut lights = Vec::with_capacity(inner.lights.len());
        let heard: Vec<_> = inner.lights.iter().map(|l| (inner.heard_adv(l), inner.heard_signal(l, now))).collect();
        for (l, (heard, heard_signal)) in inner.lights.iter_mut().zip(heard) {
            l.count(self.origin, now, watching);
            // Being connected is the best kind of being heard, and the reports
            // stop while it lasts.
            let last_heard = if l.connected { Some(now) } else { heard.max(l.up_until) };
            let word = l.word(heard, inner.running_since, now);
            let (drops, up) = l.timeline.totals(since_origin);
            let model = l.model();
            let state = l.desired.as_ref().map(|d| d.current());
            lights.push(LightView {
                mac: l.info.mac.clone(),
                name: l.info.name.clone(),
                label: l.info.label.clone(),
                model: model.map(|m| m.name.clone()),
                shape: model.map_or_else(|| Shape::guess(&l.info.name), |m| m.shape()),
                universe: l.info.universe,
                address: l.info.address,
                channels: l.info.profile.channel_count(),
                profile: l.info.profile.as_str(),
                word,
                connected: l.connected,
                since: l.since.map(|t| clock.at(t)),
                heard: last_heard.filter(|_| !l.connected).map(|t| clock.at(t)),
                signal: if l.connected { l.signal } else { heard_signal.map(|(_, dbm)| dbm) },
                drops,
                up,
                strip: l.timeline.strip(since_origin),
                signals: l
                    .signals
                    .iter()
                    .filter(|(t, _)| now.saturating_duration_since(*t) <= DAY)
                    .map(|(t, v)| (clock.at(*t), *v))
                    .collect(),
                battery: l.battery.filter(|_| !l.external_power),
                external_power: l.external_power,
                temperature: l.temperature.filter(|_| l.connected),
                firmware: l.firmware.map(version_text),
                update: l.update.as_ref().map(|u| UpdateView {
                    file: u.file.clone(),
                    from: u.from.map(version_text),
                    to: version_text(u.to),
                    stage: match u.stage {
                        Stage::Sending(_) => "sending",
                        Stage::Restarting => "restarting",
                        Stage::Done => "done",
                        Stage::Failed(_) => "failed",
                    },
                    percent: match &u.stage {
                        Stage::Sending(p) => p.percent(),
                        Stage::Failed(_) => 0,
                        _ => 100,
                    },
                    left: u.left(now),
                    why: match &u.stage {
                        Stage::Failed(why) => Some(why.clone()),
                        _ => None,
                    },
                    at: clock.at(u.since),
                }),
                white: (l.info.cct.0 as u16 * 100, l.info.cct.1 as u16 * 100),
                color: state.as_ref().map(ColorView::of),
                // The same state on the wire as wanted: it is on the light.
                delivered: l.connected && state.is_some() && l.sent == state,
                dmx: l.dmx.clone(),
            });
        }
        let bluetooth = match (&inner.phase, inner.stalled, inner.discovery_stuck) {
            (Phase::NoAdapter, ..) => "no_adapter",
            (Phase::Running, true, _) => "stalled",
            (Phase::Running, _, true) => "stuck",
            (Phase::Running, ..) => "working",
            _ => "starting",
        };
        let fresh = |t: &Instant| now.saturating_duration_since(*t) < ARTNET_FRESH;
        Snapshot {
            version: env!("CARGO_PKG_VERSION"),
            started: clock.at(self.origin),
            phase: match &inner.phase {
                Phase::Starting => "starting",
                Phase::Running => "running",
                Phase::Restarting => "restarting",
                Phase::Failed(_) => "failed",
                Phase::NoAdapter => "no_adapter",
            },
            problem: match &inner.phase {
                Phase::Failed(why) => Some(why.clone()),
                _ => None,
            },
            adapter: inner.adapter.as_ref().map(|(id, name)| AdapterView { id: id.clone(), name: name.clone() }),
            bluetooth,
            artnet: ArtnetView {
                receiving: inner.artnet_last.as_ref().is_some_and(fresh),
                last: inner.artnet_last.map(|t| clock.at(t)),
                from: inner.senders.iter().filter(|(_, t)| fresh(t)).map(|(s, _)| s.clone()).collect(),
            },
            resets: resets
                .iter()
                .filter(|r| now.saturating_duration_since(r.at) <= DAY)
                .map(|r| (clock.at(r.at), reset_text(r)))
                .collect(),
            lights,
            log: inner
                .log
                .iter()
                .rev()
                .map(|e| LogView {
                    at: clock.at(e.last),
                    tone: e.tone,
                    subject: e.subject.clone(),
                    text: e.text.clone(),
                    count: e.count,
                })
                .collect(),
        }
    }
}

/// A reset in the few words the page has for it. Pure.
fn reset_text(r: &ResetRecord) -> String {
    let (what, about) = (
        match r.step {
            Step::CycleAdapter => "reset",
            Step::RestartDaemon => "bluetoothd restarted",
        },
        &r.subject,
    );
    match r.problem {
        Problem::Requested => format!("{what} from {about}"),
        Problem::LightUnreachable => format!("{what} for {about}"),
        Problem::StaleRecord => format!("{what}, {about} was stuck"),
        Problem::ScanBlocked => format!("{what}, scans would not start"),
        Problem::ControllerStalled => format!("{what}, the adapter had stopped sending"),
        Problem::ControllerDeaf => format!("{what}, the adapter had stopped hearing"),
        Problem::DaemonSilent => format!("{what}, it had stopped answering"),
        Problem::DiscoveryStuck => format!("{what}, searching was stuck"),
        Problem::KernelStuck => format!("{what}, a link was stuck closing"),
    }
}

/// Turns the monotonic clock into seconds since 1970.
struct Clock {
    now: Instant,
    /// `now`, since 1970. Not in whole seconds: the same moment read twice
    /// would come out a second apart, and look like news.
    wall: Duration,
}

impl Clock {
    fn at(&self, t: Instant) -> u64 {
        self.wall.saturating_sub(self.now.saturating_duration_since(t)).as_secs()
    }
}

/// `3 s`, `27 s`, `4 min`, `6 h`, `3 d`.
pub fn ago(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..=119 => format!("{s} s"),
        s @ 120..=7199 => format!("{} min", s / 60),
        s @ 7200..=172_799 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86_400),
    }
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub version: &'static str,
    pub started: u64,
    pub phase: &'static str,
    pub problem: Option<String>,
    pub adapter: Option<AdapterView>,
    pub bluetooth: &'static str,
    pub artnet: ArtnetView,
    pub resets: Vec<(u64, String)>,
    pub lights: Vec<LightView>,
    /// Sent on its own in the live feed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<LogView>,
}

#[derive(Debug, Serialize)]
pub struct AdapterView {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct ArtnetView {
    pub receiving: bool,
    pub last: Option<u64>,
    pub from: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct LogView {
    pub at: u64,
    pub tone: Tone,
    pub subject: String,
    pub text: String,
    pub count: u32,
}

#[derive(Debug, Serialize)]
pub struct LightView {
    pub mac: String,
    pub name: String,
    pub label: String,
    pub model: Option<String>,
    pub shape: Shape,
    pub universe: u16,
    pub address: u16,
    pub channels: u16,
    pub profile: &'static str,
    pub word: LightWord,
    pub connected: bool,
    pub since: Option<u64>,
    /// When it was last heard; absent while it is connected.
    pub heard: Option<u64>,
    pub signal: Option<i16>,
    pub drops: u32,
    pub up: Option<f32>,
    pub strip: Vec<Option<i8>>,
    pub signals: Vec<(u64, i16)>,
    pub battery: Option<u8>,
    pub external_power: bool,
    pub temperature: Option<i16>,
    pub firmware: Option<String>,
    pub update: Option<UpdateView>,
    pub white: (u16, u16),
    pub color: Option<ColorView>,
    pub delivered: bool,
    pub dmx: Vec<u8>,
}

/// A light's last firmware update.
#[derive(Debug, Serialize)]
pub struct UpdateView {
    pub file: String,
    pub from: Option<String>,
    pub to: String,
    /// `sending`, `restarting`, `done` or `failed`.
    pub stage: &'static str,
    pub percent: u8,
    /// Seconds until it has all of it.
    pub left: Option<u64>,
    /// Why it failed.
    pub why: Option<String>,
    /// When it got to this stage.
    pub at: u64,
}

/// A light's state the way the page shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColorView {
    /// The color at full brightness, `#rrggbb`: a dim one would only look black.
    pub css: String,
    /// Its brightness in percent; 0 for a light that is meant to be dark.
    pub level: u8,
    /// Nothing has asked for a state yet and the light is being left alone.
    pub untouched: bool,
    /// What it is made of, as `(label, value)`.
    pub parts: Vec<(&'static str, String)>,
}

impl ColorView {
    pub fn of(st: &LightState) -> Self {
        let bright = ("brightness", format!("{} %", st.brightness));
        let (rgb, level, parts) = match st.mode {
            Mode::Hsi => (
                hsv(st.hue as f64, st.sat as f64 / 100.0),
                st.brightness,
                vec![("hue", format!("{}°", st.hue)), ("saturation", format!("{} %", st.sat)), bright],
            ),
            Mode::Cct => (
                kelvin(st.cct as f64 * 100.0),
                st.brightness,
                vec![("white", format!("{} K", st.cct as u32 * 100)), ("green/magenta", format!("{:+}", st.gm)), bright],
            ),
            Mode::Xy => (
                xy(st.x as f64 / 10_000.0, st.y as f64 / 10_000.0),
                st.brightness,
                vec![
                    ("x", format!("{:.3}", st.x as f64 / 10_000.0)),
                    ("y", format!("{:.3}", st.y as f64 / 10_000.0)),
                    bright,
                ],
            ),
            Mode::Rgbcw => {
                let (rgb, level) = rgbcw(st);
                let level = (level as u32 * st.brightness as u32 / 100) as u8;
                (
                    rgb,
                    level,
                    vec![
                        ("red green blue", format!("{} {} {}", st.r, st.g, st.b)),
                        ("cool, warm", format!("{} {}", st.cw, st.ww)),
                        ("brightness", format!("{level} %")),
                    ],
                )
            }
            Mode::Fx => (
                hsv(st.hue as f64, st.sat as f64 / 100.0),
                st.brightness,
                vec![("effect", effect_name(st.fx_id)), ("speed", st.fx_speed.to_string()), bright],
            ),
            Mode::Pixel => (
                pixels(st),
                st.brightness,
                vec![("pixel effect", pixel_effect_name(st.pixel_effect).to_string()), ("speed", st.pixel_speed.to_string()), bright],
            ),
        };
        Self {
            css: format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]),
            level: if st.power { level } else { 0 },
            untouched: st.seed,
            parts,
        }
    }
}

/// The app's names for the built-in effects, in id order from 1.
const EFFECTS: [&str; 18] = [
    "lightning", "paparazzi", "defective bulb", "explosion", "welding", "cct flash", "hue flash", "cct pulse",
    "hue pulse", "cop car", "candlelight", "hue loop", "cct loop", "int loop", "tv screen", "fireworks", "party",
    "music",
];

fn effect_name(id: u8) -> String {
    match EFFECTS.get((id as usize).wrapping_sub(1)) {
        Some(name) => name.to_string(),
        None => format!("number {id}"),
    }
}

fn pixel_effect_name(id: u8) -> &'static str {
    match id {
        1 => "color replacement",
        3 => "one color moving",
        4 => "two colors moving",
        5 => "three colors moving",
        7 => "fire",
        _ => "other",
    }
}

fn byte(v: f64) -> u8 {
    (v * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Hue in degrees, saturation 0 to 1, at full value.
fn hsv(hue: f64, sat: f64) -> [u8; 3] {
    let part = |n: f64| {
        let k = (n + hue.rem_euclid(360.0) / 60.0) % 6.0;
        byte(1.0 - sat.clamp(0.0, 1.0) * k.min(4.0 - k).clamp(0.0, 1.0))
    };
    [part(5.0), part(3.0), part(1.0)]
}

/// Roughly how a white of `k` kelvin looks on a screen (Tanner Helland's fit),
/// which is all a swatch needs.
fn kelvin(k: f64) -> [u8; 3] {
    let t = k.clamp(1000.0, 40_000.0) / 100.0;
    let of = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    let red = if t <= 66.0 { 255.0 } else { 329.698_727_446 * (t - 60.0).powf(-0.133_204_759_2) };
    let green = if t <= 66.0 {
        99.470_802_586_1 * t.ln() - 161.119_568_166_1
    } else {
        288.122_169_528_3 * (t - 60.0).powf(-0.075_514_849_2)
    };
    let blue = if t >= 66.0 {
        255.0
    } else if t <= 19.0 {
        0.0
    } else {
        138.517_731_223_1 * (t - 10.0).ln() - 305.044_792_730_7
    };
    [of(red), of(green), of(blue)]
}

/// Scale linear light so its strongest part is full, and encode it for a screen.
fn screen(linear: [f64; 3]) -> [u8; 3] {
    let max = linear.iter().cloned().fold(0.0, f64::max);
    if max <= 0.0 {
        return [255, 255, 255];
    }
    linear.map(|v| {
        let v = (v / max).clamp(0.0, 1.0);
        byte(if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 })
    })
}

fn xy(x: f64, y: f64) -> [u8; 3] {
    if y <= 0.0 {
        return [255, 255, 255];
    }
    let (cx, cz) = (x / y, (1.0 - x - y).max(0.0) / y);
    screen([
        3.2406 * cx - 1.5372 - 0.4986 * cz,
        -0.9689 * cx + 1.8758 + 0.0415 * cz,
        0.0557 * cx - 0.2040 + 1.0570 * cz,
    ])
}

/// The mix of the five banks at full value, and how bright the strongest is.
fn rgbcw(st: &LightState) -> ([u8; 3], u8) {
    let max = [st.r, st.g, st.b, st.cw, st.ww].into_iter().max().unwrap_or(0);
    let (cool, warm) = (kelvin(6500.0), kelvin(2700.0));
    let mix = |i: usize, own: u8| own as f64 + st.cw as f64 * cool[i] as f64 / 255.0 + st.ww as f64 * warm[i] as f64 / 255.0;
    let sum = [mix(0, st.r), mix(1, st.g), mix(2, st.b)];
    let top = sum.iter().cloned().fold(0.0, f64::max);
    let rgb = if top <= 0.0 { [255; 3] } else { sum.map(|v| byte(v / top)) };
    (rgb, ((max as u32 * 100 + 127) / 255) as u8)
}

/// The first lit segment stands for the whole tube.
fn pixels(st: &LightState) -> [u8; 3] {
    use crate::protocol::pixel::Block;
    for b in st.pixel_blocks() {
        match *b {
            Block::Hsi { hue, sat, .. } => return hsv(hue as f64, sat as f64 / 100.0),
            Block::Cct { cct, .. } => return kelvin(cct as f64 * 100.0),
            Block::Off => {}
        }
    }
    [255, 255, 255]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desired::Wanted;

    const A: &str = "AA:BB:CC:DD:EE:01";
    const B: &str = "AA:BB:CC:DD:EE:02";

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn cfg(mac: &str, name: &str, address: u16) -> (LightCfg, String) {
        let light = LightCfg {
            mac: mac.into(),
            name: Some(name.into()),
            driver: "auto".into(),
            profile: "rgb".into(),
            universe: 0,
            address,
            power_on_connect: true,
            cct_min: 25,
            cct_max: 100,
            cmd_type: 2,
        };
        (light, name.to_string())
    }

    /// A bridge that has been running since `t0`, with two lights.
    fn running(t0: Instant) -> Status {
        let st = Status::new(t0, SharedHistory::default());
        st.set_lights(&[cfg(A, "TL120C", 1), cfg(B, "Key", 6)], t0);
        st.set_phase(Phase::Running, t0);
        st
    }

    fn view(st: &Status, now: Instant) -> Snapshot {
        st.snapshot(now, UNIX_EPOCH + secs(1_000_000))
    }

    fn texts(s: &Snapshot) -> Vec<String> {
        s.log.iter().map(|e| format!("{} {} x{}", e.subject, e.text, e.count)).collect()
    }

    #[test]
    fn an_update_is_followed_until_the_light_says_what_it_runs() {
        let t0 = Instant::now();
        let st = running(t0);
        let update = |now| view(&st, now).lights[0].update.as_ref().map(|u| (u.stage, u.percent, u.left, u.why.clone()));
        let word = |now| view(&st, now).lights[0].word;
        st.connected(A, Some(-50), t0);
        st.firmware(A, (0, 1, 3), t0);
        assert_eq!((update(t0), st.updating()), (None, None));
        assert_eq!(st.connected_for(A, t0 + secs(30)), Some(secs(30)));
        assert_eq!(st.connected_for(B, t0 + secs(30)), None);

        st.update_begins(A, "TL21C_V0.1.4.bin", (0, 1, 4), 1000, t0 + secs(100));
        assert_eq!(update(t0 + secs(100)), Some(("sending", 0, None, None)));
        assert_eq!((word(t0 + secs(100)), st.updating().as_deref()), (LightWord::Updating, Some("TL120C")));
        // A percent of it is too little to go by, and so is a second.
        st.update_progress(A, Progress { sent: 10, size: 1000, resends: 0 });
        assert_eq!(update(t0 + secs(110)), Some(("sending", 1, None, None)));
        st.update_progress(A, Progress { sent: 250, size: 1000, resends: 3 });
        assert_eq!(update(t0 + secs(101)), Some(("sending", 25, None, None)));
        assert_eq!(update(t0 + secs(140)), Some(("sending", 25, Some(120), None)));

        st.update_ends(A, Ok(()), t0 + secs(200));
        st.hung_up(A, t0 + secs(202));
        assert_eq!(update(t0 + secs(202)), Some(("restarting", 100, None, None)));
        assert_eq!((word(t0 + secs(210)), st.updating()), (LightWord::Updating, None), "others may go on");
        // One that stays away is not said to be restarting for ever.
        assert_ne!(word(t0 + secs(400)), LightWord::Updating);
        // What comes late changes nothing.
        st.update_progress(A, Progress { sent: 500, size: 1000, resends: 3 });
        st.update_ends(A, Err("too late"), t0 + secs(203));
        assert_eq!(update(t0 + secs(203)), Some(("restarting", 100, None, None)));

        st.connected(A, Some(-50), t0 + secs(215));
        assert_eq!((update(t0 + secs(215)), word(t0 + secs(215))), (Some(("done", 100, None, None)), LightWord::Connected));
        st.firmware(A, (0, 1, 4), t0 + secs(216));
        let s = view(&st, t0 + secs(216));
        let u = s.lights[0].update.as_ref().unwrap();
        assert_eq!((u.from.as_deref(), u.to.as_str(), u.file.as_str(), u.stage), (Some("0.1.3"), "0.1.4", "TL21C_V0.1.4.bin", "done"));
        assert!(texts(&s).contains(&"TL120C sending firmware 0.1.4 x1".to_string()), "{:?}", texts(&s));
        assert_eq!(s.lights[0].drops, 0, "it was not lost, it restarted");
        assert!(s.lights[1].update.is_none());

        // Back, and still on the old one: the light turned it down after all.
        st.update_begins(A, "x.bin", (0, 1, 5), 1000, t0 + secs(300));
        st.update_ends(A, Ok(()), t0 + secs(400));
        st.connected(A, None, t0 + secs(420));
        st.firmware(A, (0, 1, 4), t0 + secs(421));
        assert_eq!(update(t0 + secs(421)), Some(("failed", 0, None, Some("it still runs 0.1.4".into()))));

        // Broken off.
        st.update_begins(A, "x.bin", (0, 1, 5), 1000, t0 + secs(500));
        st.update_ends(A, Err("the light stopped answering"), t0 + secs(510));
        assert_eq!(update(t0 + secs(511)), Some(("failed", 0, None, Some("the light stopped answering".into()))));
        assert_eq!(st.updating(), None);
        assert!(texts(&view(&st, t0 + secs(511))).contains(&"TL120C update failed: the light stopped answering x1".to_string()));

        // The bridge goes down under it, and must not wait for it ever after.
        st.update_begins(A, "x.bin", (0, 1, 5), 1000, t0 + secs(600));
        st.set_phase(Phase::NoAdapter, t0 + secs(610));
        assert_eq!(update(t0 + secs(611)), Some(("failed", 0, None, Some("the bridge was restarted".into()))));
        assert_eq!(st.updating(), None);
    }

    #[test]
    fn a_day_splits_into_steps_and_unknown_time_stays_unknown() {
        let t0 = Instant::now();
        let st = running(t0);
        // Connected after 5 minutes, dropped 2.5 steps in.
        st.connected(A, Some(-50), t0 + secs(300));
        st.dropped(A, t0 + secs(2250));
        let s = view(&st, t0 + secs(2700));
        let strip = &s.lights[0].strip;
        assert_eq!(strip.len(), BINS);
        // Step 0: 10 of 15 minutes. Step 1: all of it. Step 2: half. The current
        // one (step 3) has only just begun.
        assert_eq!(&strip[BINS - 4..], &[Some(67), Some(100), Some(50), None]);
        // Before the process started nothing is known, which is not "down".
        assert!(strip[..BINS - 4].iter().all(Option::is_none));
        assert_eq!(s.lights[0].drops, 1);
        assert_eq!(s.lights[0].up, Some(72.2));
        // The other light was watched all along and never there.
        assert_eq!(&s.lights[1].strip[BINS - 4..], &[Some(AWAY), Some(AWAY), Some(AWAY), None]);
        assert_eq!(s.lights[1].up, Some(0.0));
        assert_eq!(s.lights[1].since, None);
    }

    #[test]
    fn old_steps_fall_off_the_strip() {
        let t0 = Instant::now();
        let st = running(t0);
        st.connected(A, None, t0);
        st.dropped(A, t0 + secs(60));
        let s = view(&st, t0 + DAY - secs(1));
        assert_eq!((s.lights[0].strip[0], s.lights[0].drops), (Some(7), 1));
        // Two days later, in one go: nothing of the first day is left.
        let s = view(&st, t0 + DAY * 2);
        assert_eq!(s.lights[0].drops, 0);
        assert!(s.lights[0].strip[..BINS - 1].iter().all(|p| *p == Some(AWAY)));
    }

    #[test]
    fn a_light_that_is_heard_but_cannot_connect_is_not_away() {
        let t0 = Instant::now();
        let st = running(t0);
        let heard = Arc::new(Heard::new([crate::config::parse_mac(A).unwrap()]));
        heard.set_listening(true);
        st.set_heard(Some(heard.clone()));
        let advert = |at: Instant| {
            // An LE advertising report from A, as the controller sends it.
            let mut p = vec![0x04, 0x3E, 12, 0x02, 1, 0x00, 0x01];
            p.extend(crate::config::parse_mac(A).unwrap().iter().rev());
            p.extend([0, 0xC4]);
            heard.note(&p, at);
        };
        for s in (0..3600).step_by(10) {
            if (1000..1700).contains(&s) {
                advert(t0 + secs(s));
            }
            st.tick(t0 + secs(s));
        }
        let s = view(&st, t0 + secs(3601));
        assert_eq!(&s.lights[0].strip[BINS - 5..], &[Some(AWAY), Some(0), Some(AWAY), Some(AWAY), Some(AWAY)]);
        assert_eq!(s.lights[0].heard, Some(1_000_000 - 3601 + 1690));
        // How strongly it was heard is all there is to know of its signal: one
        // point in five minutes on the plot, and gone with the light.
        assert_eq!(s.lights[0].signals.iter().map(|p| p.1).collect::<Vec<_>>(), [-60; 3]);
        assert_eq!(s.lights[0].signal, None);
        advert(t0 + secs(3700));
        assert_eq!(view(&st, t0 + secs(3701)).lights[0].signal, Some(-60));
        st.connected(A, None, t0 + secs(3702));
        assert_eq!(view(&st, t0 + secs(3703)).lights[0].signal, Some(-60), "until its link is measured");
        st.signal(A, -52, t0 + secs(3710));
        assert_eq!(view(&st, t0 + secs(3711)).lights[0].signal, Some(-52));
    }

    #[test]
    fn a_short_gap_never_rounds_away() {
        assert_eq!(percent(secs(899), secs(900)), 99);
        assert_eq!(percent(Duration::from_millis(10), secs(900)), 1);
        assert_eq!(percent(secs(900), secs(900)), 100);
        assert_eq!(percent(Duration::ZERO, secs(900)), 0);
    }

    #[test]
    fn a_restart_is_not_a_drop_and_keeps_the_history() {
        let t0 = Instant::now();
        let st = running(t0);
        st.connected(A, Some(-50), t0);
        st.set_phase(Phase::Restarting, t0 + secs(100));
        st.set_lights(&[cfg(A, "Renamed", 1)], t0 + secs(101));
        st.set_phase(Phase::Running, t0 + secs(110));
        st.connected(A, Some(-51), t0 + secs(112));
        let s = view(&st, t0 + secs(200));
        assert_eq!(s.lights.len(), 1, "the other light was removed from the config");
        let l = &s.lights[0];
        assert_eq!((l.name.as_str(), l.drops, l.connected), ("Renamed", 0, true));
        assert_eq!(l.signals.len(), 2);
        // The 10 seconds nobody was watching are not counted either way:
        // 100 + 88 of 190 seconds.
        assert_eq!(l.up, Some(98.9));
    }

    #[test]
    fn the_words_follow_what_is_known() {
        let t0 = Instant::now();
        let st = Status::new(t0, SharedHistory::default());
        st.set_lights(&[cfg(A, "TL120C", 1)], t0);
        let word = |st: &Status, at: u64| view(st, t0 + secs(at)).lights[0].word;
        assert_eq!(word(&st, 0), LightWord::NoBluetooth);
        st.set_phase(Phase::Running, t0);
        assert_eq!(word(&st, 5), LightWord::Connecting, "it has not had time to be found");
        assert_eq!(word(&st, 60), LightWord::NotHeard);
        st.found(A, "NW-20240047&00000000", t0 + secs(70));
        assert_eq!(word(&st, 80), LightWord::Connecting);
        assert_eq!(word(&st, 300), LightWord::NotHeard);
        // A change of the config says nothing about a light that is away...
        st.set_phase(Phase::Restarting, t0 + secs(300));
        st.set_lights(&[cfg(A, "TL120C", 1), cfg(B, "New", 6)], t0 + secs(300));
        st.set_phase(Phase::Running, t0 + secs(300));
        assert_eq!(word(&st, 300), LightWord::NotHeard);
        assert_eq!(view(&st, t0 + secs(300)).lights[1].word, LightWord::Connecting, "a new one has its time");
        // ...but an adapter that was gone may have been why.
        st.set_phase(Phase::NoAdapter, t0 + secs(300));
        st.set_phase(Phase::Running, t0 + secs(300));
        assert_eq!(word(&st, 300), LightWord::Connecting);
        st.connected(A, None, t0 + secs(301));
        assert_eq!(word(&st, 302), LightWord::Connected);
        st.dropped(A, t0 + secs(400));
        st.parked(A, true, t0 + secs(401));
        assert_eq!(word(&st, 402), LightWord::Stuck);
        st.set_phase(Phase::NoAdapter, t0 + secs(500));
        assert_eq!(word(&st, 501), LightWord::NoBluetooth);
    }

    #[test]
    fn advertising_reports_outrank_a_stale_scan_result() {
        let t0 = Instant::now();
        let st = running(t0);
        let heard = Arc::new(Heard::new([crate::config::parse_mac(A).unwrap()]));
        st.set_heard(Some(heard.clone()));
        // The system still lists the light it cannot hear any more.
        st.found(A, "", t0 + secs(100));
        assert_eq!(view(&st, t0 + secs(101)).lights[0].word, LightWord::Connecting, "reports are not being read");
        heard.set_listening(true);
        assert_eq!(view(&st, t0 + secs(101)).lights[0].word, LightWord::NotHeard);
    }

    #[test]
    fn a_light_that_keeps_dropping_is_called_that_until_it_holds() {
        let t0 = Instant::now();
        let st = running(t0);
        let mut t = t0;
        for _ in 0..3 {
            st.connected(A, Some(-80), t);
            t += secs(5);
            st.dropped(A, t);
            t += secs(20);
        }
        assert_eq!(view(&st, t).lights[0].word, LightWord::Dropping);
        // Up again, but not for long enough to believe it.
        st.connected(A, Some(-80), t);
        assert_eq!(view(&st, t + secs(60)).lights[0].word, LightWord::Dropping);
        assert_eq!(view(&st, t + FLAP_CLEARS).lights[0].word, LightWord::Connected);
        // The first round is told in full, then one line does the counting.
        let s = view(&st, t);
        assert_eq!(
            texts(&s),
            ["TL120C dropped after 5 s x3", "TL120C connected x1", "TL120C connected x1", "TL120C connected x1"]
        );
        assert_eq!(s.lights[0].drops, 3);
    }

    #[test]
    fn a_bluetooth_reset_is_blamed_for_the_drops_it_causes() {
        let t0 = Instant::now();
        let st = running(t0);
        let mut t = t0;
        for _ in 0..4 {
            st.connected(A, None, t);
            t += secs(60);
            st.resets.pretend(t, Problem::LightUnreachable, "Key");
            st.dropped(A, t + secs(1));
            t += secs(20);
        }
        let s = view(&st, t);
        assert_eq!(s.lights[0].drops, 4, "they still count as drops");
        assert_ne!(s.lights[0].word, LightWord::Dropping, "but not against the light");
        // The log says "reset", not what every light did because of it.
        assert_eq!(texts(&s).iter().filter(|l| l.contains("TL120C")).count(), 1);
        // One that does not come back soon is news when it does.
        st.resets.pretend(t, Problem::LightUnreachable, "Key");
        st.connected(A, None, t + secs(600));
        assert_eq!(texts(&view(&st, t + secs(601)))[0], "TL120C connected x1");
        assert_eq!(s.resets.len(), 4);
        // A day later they are gone.
        assert!(view(&st, t + DAY + secs(1)).resets.is_empty());
    }

    #[test]
    fn every_reset_is_in_the_log_once_and_says_why() {
        let t0 = Instant::now();
        let st = running(t0);
        for (i, (problem, subject)) in [
            (Problem::Requested, "the web page"),
            (Problem::LightUnreachable, "Key"),
            (Problem::StaleRecord, "Key"),
            (Problem::ControllerDeaf, "hci0"),
        ]
        .into_iter()
        .enumerate()
        {
            st.resets.pretend(t0 + secs(100 * i as u64), problem, subject);
            st.tick(t0 + secs(100 * i as u64 + 1));
            view(&st, t0 + secs(100 * i as u64 + 2));
        }
        let s = view(&st, t0 + secs(500));
        let want = [
            "reset, the adapter had stopped hearing",
            "reset, Key was stuck",
            "reset for Key",
            "reset from the web page",
        ];
        assert_eq!(s.log.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), want);
        assert_eq!(s.resets.iter().rev().map(|r| r.1.as_str()).collect::<Vec<_>>(), want);
    }

    #[test]
    fn a_session_that_never_was_cannot_drop() {
        let t0 = Instant::now();
        let st = running(t0);
        st.dropped(A, t0 + secs(1));
        let s = view(&st, t0 + secs(2));
        assert_eq!(s.lights[0].drops, 0);
        assert!(s.log.is_empty());
    }

    #[test]
    fn signals_are_thinned_but_every_connect_is_kept() {
        let t0 = Instant::now();
        let st = running(t0);
        st.connected(A, Some(-70), t0);
        for s in 1..=600 {
            st.signal(A, -60, t0 + secs(s));
        }
        st.connected(A, Some(-71), t0 + secs(601));
        let s = view(&st, t0 + secs(602));
        assert_eq!(s.lights[0].signals.iter().map(|p| p.1).collect::<Vec<_>>(), [-70, -60, -60, -71]);
        assert_eq!(s.lights[0].signal, Some(-71));
        // No reading is shown for a link that is not there.
        st.dropped(A, t0 + secs(700));
        assert_eq!(view(&st, t0 + secs(701)).lights[0].signal, None);
    }

    #[test]
    fn the_color_counts_as_delivered_only_once_written() {
        let t0 = Instant::now();
        let st = running(t0);
        let want = LightState { power: true, mode: Mode::Hsi, hue: 240, sat: 100, brightness: 40, ..Default::default() };
        let desired = Desired::starting_at(Wanted::baseline(&cfg(A, "TL120C", 1).0));
        desired.from_packet(want);
        st.set_desired(A, desired);
        assert!(!view(&st, t0).lights[0].delivered);
        st.connected(A, None, t0);
        assert!(!view(&st, t0).lights[0].delivered);
        st.sent(A, want);
        let s = view(&st, t0);
        assert!(s.lights[0].delivered);
        let c = s.lights[0].color.clone().unwrap();
        assert_eq!((c.css.as_str(), c.level), ("#0000ff", 40));
        st.dropped(A, t0 + secs(1));
        assert!(!view(&st, t0 + secs(2)).lights[0].delivered);
    }

    #[test]
    fn colors_come_out_at_full_brightness() {
        let hsi = |hue, sat| ColorView::of(&LightState { power: true, mode: Mode::Hsi, hue, sat, brightness: 3, ..Default::default() }).css;
        assert_eq!(hsi(0, 100), "#ff0000");
        assert_eq!(hsi(120, 100), "#00ff00");
        assert_eq!(hsi(359, 0), "#ffffff");
        assert_eq!(hsi(30, 100), "#ff8000");
        let of = |st: LightState| ColorView::of(&LightState { power: true, ..st });
        let white = |cct| of(LightState { mode: Mode::Cct, cct, ..Default::default() }).css;
        assert_eq!(white(66), "#ffffff");
        // Warm is warm, cool is cool.
        assert!(white(27).ends_with("57") && white(27).starts_with("#ff"), "{}", white(27));
        assert!(white(100).ends_with("ff") && !white(100).starts_with("#ff"), "{}", white(100));
        // Only the warm bank at half: a warm white, at half.
        let c = of(LightState { mode: Mode::Rgbcw, ww: 128, brightness: 100, ..Default::default() });
        assert_eq!((c.level, &c.css[..3]), (50, "#ff"));
        // Pure red plus nothing.
        let c = of(LightState { mode: Mode::Rgbcw, r: 255, brightness: 100, ..Default::default() });
        assert_eq!((c.level, c.css.as_str()), (100, "#ff0000"));
        // The white point comes out white, and nonsense does not panic.
        assert_eq!(xy(0.3127, 0.3290), [255, 255, 255]);
        assert_eq!(xy(0.0, 0.0), [255, 255, 255]);
        let _ = xy(0.8, 0.8);
        for id in 0..=255u8 {
            let _ = of(LightState { mode: Mode::Fx, fx_id: id, ..Default::default() });
            let _ = of(LightState { mode: Mode::Pixel, pixel_effect: id, seg_count: id, ..Default::default() });
        }
        assert_eq!(effect_name(1), "lightning");
        assert_eq!(effect_name(18), "music");
        assert_eq!(effect_name(0), "number 0");
    }

    #[test]
    fn a_light_told_to_be_off_is_dark_whatever_its_color() {
        let c = ColorView::of(&LightState { power: false, seed: true, brightness: 50, ..Default::default() });
        assert_eq!((c.level, c.untouched), (0, true));
    }

    #[test]
    fn senders_are_listed_once_and_only_while_they_send() {
        let t0 = Instant::now();
        let st = running(t0);
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        st.artnet(ip("127.0.0.1"), t0);
        st.artnet(ip("10.0.0.5"), t0 + secs(1));
        st.artnet(ip("::ffff:127.0.0.1"), t0 + secs(8));
        let s = view(&st, t0 + secs(9));
        assert!(s.artnet.receiving);
        assert_eq!(s.artnet.from, ["10.0.0.5", "127.0.0.1"]);
        assert_eq!(view(&st, t0 + secs(12)).artnet.from, ["127.0.0.1"]);
        assert!(!view(&st, t0 + secs(30)).artnet.receiving);
        // However many there are, only so many are remembered.
        for i in 0..50 {
            st.artnet(ip(&format!("10.1.0.{i}")), t0 + secs(40));
        }
        assert_eq!(view(&st, t0 + secs(41)).artnet.from.len(), SENDERS);
    }

    #[test]
    fn art_net_stopping_and_starting_is_said_once_each() {
        let t0 = Instant::now();
        let st = running(t0);
        let ticks = |from: u64, to: u64| (from..to).step_by(5).for_each(|s| st.tick(t0 + secs(s)));
        ticks(0, 100);
        assert!(view(&st, t0).log.is_empty(), "it has never arrived, so it cannot stop");
        st.artnet([10, 0, 0, 1].into(), t0 + secs(100));
        ticks(100, 200);
        st.artnet([10, 0, 0, 1].into(), t0 + secs(200));
        ticks(200, 210);
        let s = view(&st, t0 + secs(210));
        assert_eq!(texts(&s), ["art-net arriving again x1", "art-net stopped arriving x1"]);
    }

    #[test]
    fn the_log_is_newest_first_and_bounded() {
        let t0 = Instant::now();
        let st = running(t0);
        for i in 0..(LOG_LEN as u64 + 50) {
            st.event(Tone::Plain, "bridge", "note", &format!("n{i}"), t0 + secs(i));
        }
        let s = view(&st, t0 + secs(1000));
        assert_eq!(s.log.len(), LOG_LEN);
        assert_eq!(s.log[0].text, format!("n{}", LOG_LEN + 49));
        // Trouble about another light never lands on this one's line.
        st.event(Tone::Warn, "one", "no answer", "x", t0 + secs(2000));
        st.event(Tone::Warn, "two", "no answer", "x", t0 + secs(2001));
        st.event(Tone::Warn, "one", "no answer", "x", t0 + secs(2002));
        assert_eq!(texts(&view(&st, t0 + secs(2003)))[..2], ["one x x2", "two x x1"]);
    }

    #[test]
    fn times_do_not_depend_on_when_they_are_read() {
        let t0 = Instant::now();
        let st = running(t0);
        st.connected(A, None, t0 + Duration::from_millis(400));
        for ms in (1000..9000).step_by(250) {
            let d = Duration::from_millis(ms);
            let s = st.snapshot(t0 + d, UNIX_EPOCH + secs(5_000) + d);
            assert_eq!((s.lights[0].since, s.started), (Some(5000), 5000), "read {ms} ms in");
        }
    }

    #[test]
    fn durations_read_naturally() {
        for (s, want) in [(0, "0 s"), (119, "119 s"), (120, "2 min"), (7200, "2 h"), (200_000, "2 d")] {
            assert_eq!(ago(secs(s)), want);
        }
    }
}
