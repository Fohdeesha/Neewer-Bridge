//! What the web page's buttons do ([`web::Actions`]), and the one way it has
//! into the running bridge.
//!
//! The bridge comes and goes underneath: it restarts itself after a failure,
//! waits for an adapter, and starts over for a changed config. [`Control`]
//! outlives all of that. While the bridge runs, it holds a [`Handle`] to it;
//! what changes the config, or asks for a restart, is left as an [`Order`] for
//! the supervisor in `bridge.rs`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use btleplug::platform::{Adapter, Peripheral};
use futures::future::BoxFuture;
use tokio::sync::{oneshot, watch, Notify};
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};

use crate::ble;
use crate::config::{self, normalize_mac, Config, LightCfg, LightEdit};
use crate::driver::Driver;
use crate::firmware::{self, name::ModelCheck, Image};
use crate::logging::one_line;
use crate::models::{Catalog, Shape};
use crate::profile::Profile;
use crate::recovery::{ManualReset, Recovery};
use crate::scan::{ScanCoordinator, SearchGuard};
use crate::status::{ago, version_text, Status, Tone};
use crate::web::{Actions, Checked, Done, Nearby, NewLight, Refusal, Upload};

/// Something for one light's own task to do.
#[derive(Debug)]
pub enum LightCmd {
    /// Blink, and say how it went.
    Blink(oneshot::Sender<Result<()>>),
    /// Drop the link and connect again; or stop waiting, and try now.
    Reconnect,
    /// Send it new firmware.
    Update(Box<NewFirmware>),
}

/// An image on its way to a light's task.
#[derive(Debug)]
pub struct NewFirmware {
    pub image: Image,
    /// The file it came in, to show.
    pub file: String,
    /// Told when the light's task has taken it up. How it goes from there on is in
    /// the [`Status`].
    pub taken: oneshot::Sender<()>,
}

/// Where a light's task finds what it is to do. Holds one thing at a time.
#[derive(Debug, Default)]
pub struct Mailbox {
    waiting: Mutex<Option<LightCmd>>,
    arrived: Notify,
}

impl Mailbox {
    /// Leave something. Refused (`false`) while the last thing is still there.
    pub fn put(&self, cmd: LightCmd) -> bool {
        let mut waiting = lock(&self.waiting);
        if waiting.is_some() {
            return false;
        }
        *waiting = Some(cmd);
        drop(waiting);
        self.arrived.notify_one();
        true
    }

    /// Wait for the next thing. Safe to drop and call again: it is only taken
    /// by the call that returns it.
    pub async fn next(&self) -> LightCmd {
        loop {
            // Asked for before looking, so one left in between is not missed.
            let arrived = self.arrived.notified();
            if let Some(cmd) = lock(&self.waiting).take() {
                return cmd;
            }
            arrived.await;
        }
    }

    /// Throw away what has not been taken. A blink's question goes unanswered,
    /// which is an answer.
    pub fn clear(&self) {
        *lock(&self.waiting) = None;
    }
}

/// The running bridge, as far as the page needs it.
#[derive(Clone)]
pub struct Handle {
    pub adapter: Adapter,
    pub recovery: Arc<Recovery>,
    pub scan: Arc<ScanCoordinator>,
    /// One per configured light, by normalised MAC.
    pub lights: HashMap<String, Arc<Mailbox>>,
}

/// Start over with this config.
#[derive(Debug, Clone)]
pub struct Order {
    pub cfg: Config,
    /// Who or what asked, for the log.
    pub why: String,
}

/// How long a blink may take, start to finish: its light may first have to
/// notice that its link has died.
const BLINK_LIMIT: Duration = Duration::from_secs(20);
/// The same for a light that has to be connected to first.
const BLINK_NEARBY_LIMIT: Duration = Duration::from_secs(60);
/// How long a light's task may take to get to an update: it may be in the middle
/// of a probe.
const UPDATE_LIMIT: Duration = Duration::from_secs(20);
/// A light has to have held its link for this long to be sent firmware.
const STEADY: Duration = Duration::from_secs(20);
/// Roughly how many bytes of firmware a light takes in a second, for the estimate
/// before it starts.
const BYTES_PER_SEC: usize = 330;
/// The same for one with a poor signal, that loses every fifth block (a TL21C at
/// -72 to -84 dBm took 7 to 8 minutes over 54 KB).
const BYTES_PER_SEC_AFAR: usize = 115;
const AFAR_DBM: i16 = -68;
/// How often the lights in range are looked over while somebody wants to know.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// The page asks every 2 s; after this long without, nobody is looking.
const LOOK_FOR: Duration = Duration::from_secs(15);
/// A light not heard for this long is no longer offered. Longer than the pause
/// between two scan bursts, or the list would blink.
const NEARBY_FOR: Duration = Duration::from_secs(60);
/// The most new lights offered at once.
const MAX_NEARBY: usize = 50;

/// The search for new lights, while the page has it running.
#[derive(Default)]
struct Search {
    /// When somebody last asked.
    asked: Option<Instant>,
    /// The task that is looking.
    task: Option<AbortHandle>,
    found: HashMap<String, (Nearby, Instant)>,
}

impl Search {
    fn is_running(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }
}

pub struct Control {
    /// The config file, if the bridge was started from one.
    path: Option<PathBuf>,
    status: Arc<Status>,
    web: watch::Sender<config::Web>,
    handle: Mutex<Option<Handle>>,
    order: Mutex<Option<Order>>,
    ordered: Notify,
    /// Held while the config file is read, changed and written.
    editing: tokio::sync::Mutex<()>,
    /// Held while a light that is not ours is being blinked.
    blinking: tokio::sync::Mutex<()>,
    search: Arc<Mutex<Search>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Control {
    pub fn new(path: Option<PathBuf>, status: Arc<Status>, web: config::Web) -> Arc<Self> {
        Arc::new(Self {
            path,
            status,
            web: watch::channel(web).0,
            handle: Mutex::new(None),
            order: Mutex::new(None),
            ordered: Notify::new(),
            editing: tokio::sync::Mutex::new(()),
            blinking: tokio::sync::Mutex::new(()),
            search: Arc::default(),
        })
    }

    /// The page's own settings, as they change.
    pub fn web_settings(&self) -> watch::Receiver<config::Web> {
        self.web.subscribe()
    }

    /// The bridge is running (or no longer is).
    pub fn set_handle(&self, handle: Option<Handle>) {
        *lock(&self.handle) = handle;
        // A search looks through the run it was started in, whose scans are
        // over. The next question starts one in the new run.
        if let Some(task) = lock(&self.search).task.take() {
            task.abort();
        }
    }

    fn handle(&self) -> Done<Handle> {
        lock(&self.handle).clone().ok_or_else(|| Refusal::Busy("the bridge is not running right now".into()))
    }

    /// Wait for an order to start over. Safe to drop and call again: an order
    /// is only ever taken by the call that returns it.
    pub async fn ordered(&self) -> Order {
        loop {
            // Asked for before looking, so one left in between is not missed.
            let notified = self.ordered.notified();
            if let Some(order) = lock(&self.order).take() {
                return order;
            }
            notified.await;
        }
    }

    /// Leave an order, in place of one that is still waiting: the config comes from
    /// the file, so the newer one has both changes in it.
    fn leave(&self, order: Order) {
        self.web.send_if_modified(|held| {
            let new = *held != order.cfg.web;
            held.clone_from(&order.cfg.web);
            new
        });
        *lock(&self.order) = Some(order);
        self.ordered.notify_one();
    }

    fn path(&self) -> Done<&PathBuf> {
        self.path.as_ref().ok_or_else(|| Refusal::Failed("the bridge was not started from a config file".into()))
    }

    fn label(&self, mac: &str) -> String {
        self.status.label(mac).unwrap_or_else(|| normalize_mac(mac))
    }

    /// Change the config file with `change`, and start over with the result.
    async fn change<F>(&self, why: String, change: F) -> Done
    where
        F: FnOnce(PathBuf) -> Result<Config> + Send + 'static,
    {
        let path = self.path()?.clone();
        let _editing = self.editing.lock().await;
        self.not_updating()?;
        // File access, and the flush to disk can take its time.
        let cfg = tokio::task::spawn_blocking(move || change(path))
            .await
            .map_err(|e| Refusal::Failed(e.to_string()))?
            .map_err(|e| {
                warn!(error = %one_line(&e), "a change from the web page was refused");
                refusal(&e)
            })?;
        info!("{why} — starting over with the new config");
        self.status.event(Tone::Plain, "bridge", "config", &why, Instant::now());
        self.leave(Order { cfg, why });
        Ok(())
    }

    /// Refuse what would cut off a firmware update.
    fn not_updating(&self) -> Done {
        match self.status.updating() {
            Some(label) => Err(Refusal::Busy(format!("wait until {label} has its new firmware"))),
            None => Ok(()),
        }
    }

    async fn update(&self, up: Upload) -> Done<Checked> {
        let (mac, file, start) = (normalize_mac(&up.mac), up.file.clone(), up.start);
        let (checked, image) = look_over(&self.status, up)?;
        if !start {
            return Ok(checked);
        }
        if checked.version.is_none() {
            return Err(Refusal::Invalid("say which version it is".into()));
        }
        // Held until the light's task has it, so no change to the config can come
        // in between and take the bridge down under it.
        let Ok(_editing) = self.editing.try_lock() else {
            return Err(Refusal::Busy("the config is being changed right now".into()));
        };
        self.not_updating()?;
        let label = self.label(&mac);
        match self.status.connected_for(&mac, Instant::now()) {
            None => return Err(Refusal::Busy(format!("{label} is not connected"))),
            Some(held) if held < STEADY => {
                return Err(Refusal::Busy(format!("{label} has only just connected, try again in a moment")));
            }
            Some(_) => {}
        }
        let (taken, rx) = oneshot::channel();
        self.tell(&mac, LightCmd::Update(Box::new(NewFirmware { image, file, taken })))?;
        match tokio::time::timeout(UPDATE_LIMIT, rx).await {
            Ok(Ok(())) => Ok(checked),
            Ok(Err(_)) => Err(Refusal::Failed(format!("{label} dropped its link"))),
            Err(_) => Err(Refusal::Failed(format!("{label} is not answering"))),
        }
    }

    /// Hand a light's task something to do.
    fn tell(&self, mac: &str, cmd: LightCmd) -> Done {
        let handle = self.handle()?;
        let to = handle
            .lights
            .get(&normalize_mac(mac))
            .ok_or_else(|| Refusal::Unknown(format!("{mac} is not in the config")))?;
        if to.put(cmd) {
            Ok(())
        } else {
            Err(Refusal::Busy("it is still busy with the last thing".into()))
        }
    }

    async fn blink_ours(&self, mac: &str) -> Done {
        self.not_updating()?;
        if !self.status.is_connected(mac) {
            return Err(Refusal::Busy(format!("{} is not connected", self.label(mac))));
        }
        let (tx, rx) = oneshot::channel();
        self.tell(mac, LightCmd::Blink(tx))?;
        match tokio::time::timeout(BLINK_LIMIT, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            // A write failed (the log says which), or its session ended with the
            // question still open.
            Ok(Ok(Err(_)) | Err(_)) => Err(Refusal::Failed(format!("{} dropped its link", self.label(mac)))),
            Err(_) => Err(Refusal::Failed(format!("{} is not answering", self.label(mac)))),
        }
    }

    async fn blink_theirs(&self, mac: &str) -> Done {
        let mac = checked_mac(mac)?;
        self.not_updating()?;
        if self.status.label(&mac).is_some() {
            return Err(Refusal::Invalid("it is one of the bridge's own lights now".into()));
        }
        let handle = self.handle()?;
        let Ok(_blinking) = self.blinking.try_lock() else {
            return Err(Refusal::Busy("another light is still blinking".into()));
        };
        // Not in the middle of a reset.
        handle.recovery.step_over().await;
        let found = ble::find_scanned(&handle.adapter, &mac).await.map_err(|e| Refusal::Failed(one_line(&e)))?;
        let Some((light, name, _)) = found else {
            return Err(Refusal::Unknown("it is not in range any more".into()));
        };
        info!(mac = %mac, name = %name, "blinking a light for the web page, to identify it");
        let blinked = tokio::time::timeout(BLINK_NEARBY_LIMIT, blink_stranger(&light, &mac, &name)).await;
        // Whatever happened, let go of it: a light that is connected to does not
        // advertise, and could be neither found nor added.
        if let Err(e) = ble::disconnect(&light).await {
            debug!(mac = %mac, error = %one_line(&e), "letting go of a light after its blink failed");
        }
        match blinked {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                warn!(mac = %mac, error = %one_line(&e), "could not blink a light for the web page");
                Err(Refusal::Failed("no connection to it, is the Neewer app holding it?".into()))
            }
            Err(_) => Err(Refusal::Failed("no answer from it".into())),
        }
    }

    /// The lights in range that are not ours, strongest first.
    fn look(&self) -> Done<Vec<Nearby>> {
        let mut search = lock(&self.search);
        // Asked for with the search held: see `set_handle`.
        let handle = self.handle()?;
        search.asked = Some(Instant::now());
        if !search.is_running() {
            let guard = handle.scan.begin_search();
            let task = tokio::spawn(keep_looking(handle.adapter, guard, self.search.clone()));
            search.task = Some(task.abort_handle());
        }
        let mut found: Vec<Nearby> = search
            .found
            .values()
            .filter(|(n, _)| self.status.label(&n.mac).is_none())
            .map(|(n, _)| n.clone())
            .collect();
        found.sort_by(|a, b| b.signal.cmp(&a.signal).then_with(|| a.mac.cmp(&b.mac)));
        found.truncate(MAX_NEARBY);
        Ok(found)
    }

    /// The config entry for a light the page wants added, with everything the
    /// page does not ask about filled in from the catalog.
    fn entry(&self, new: &NewLight) -> Done<LightCfg> {
        let mac = checked_mac(&new.mac)?;
        if self.status.label(&mac).is_some() {
            return Err(Refusal::Invalid("it is already in the config".into()));
        }
        let ble_name = lock(&self.search).found.get(&mac).map(|(n, _)| n.ble_name.clone()).unwrap_or_default();
        let model = Catalog::builtin().identify(&ble_name);
        let name = new.name.trim();
        Ok(LightCfg {
            mac,
            name: (!name.is_empty()).then(|| name.to_string()),
            driver: model.map_or("auto", |m| m.driver.as_str()).to_string(),
            profile: new.profile.clone(),
            universe: new.universe,
            address: new.address,
            power_on_connect: true,
            cct_min: model.map_or(config::DEFAULT_CCT_MIN, |m| m.cct_min),
            cct_max: model.map_or(config::DEFAULT_CCT_MAX, |m| m.cct_max),
            cmd_type: model.map_or(2, |m| m.cmd_type),
        })
    }

    async fn reset(&self) -> Done {
        self.not_updating()?;
        let handle = self.handle()?;
        match handle.recovery.reset_now("the web page").await {
            ManualReset::Ran => Ok(()),
            ManualReset::Failed(why) => Err(Refusal::Failed(format!("the reset did not work: {why}"))),
            ManualReset::Busy => Err(Refusal::Busy("the bridge is already resetting it".into())),
            ManualReset::TooSoon(wait) => {
                Err(Refusal::Busy(format!("it was only just reset, try again in {}", ago(wait.max(Duration::from_secs(1))))))
            }
            ManualReset::Unsupported => Err(Refusal::Failed("this system does not let the bridge reset it".into())),
        }
    }
}

/// What can be said about a file before a light gets it.
pub(crate) fn look_over(status: &Status, up: Upload) -> Done<(Checked, Image)> {
    let mac = checked_mac(&up.mac)?;
    let (ble_name, runs, signal) =
        status.identity(&mac).ok_or_else(|| Refusal::Unknown(format!("{mac} is not in the config")))?;
    let asked = up.version.trim();
    let version = if asked.is_empty() {
        firmware::name::version_from_filename(&up.file)
    } else {
        let parsed = firmware::name::parse_version_triplet(asked);
        Some(parsed.map_err(|_| Refusal::Invalid("a version looks like 1.2.3".into()))?)
    };
    let named = up.file.rsplit_once('.').map_or(up.file.as_str(), |(stem, _)| stem);
    let image =
        Image::new(up.bytes, version.unwrap_or_default(), named).map_err(|e| Refusal::Invalid(one_line(&e)))?;
    let sure = match firmware::name::check_model(image.names(), &up.file, &ble_name) {
        ModelCheck::Same { .. } => true,
        ModelCheck::Unknown { .. } => false,
        ModelCheck::Different { image, light } => {
            return Err(Refusal::Invalid(format!("that file is for the {image}, this light is a {light}")));
        }
    };
    let checked = Checked {
        version: version.map(|[a, b, c]| version_text((a, b, c))),
        runs: runs.map(version_text),
        size: image.size(),
        sure,
        minutes: image.size().div_ceil(60 * if signal.is_some_and(|dbm| dbm < AFAR_DBM) { BYTES_PER_SEC_AFAR } else { BYTES_PER_SEC }),
    };
    Ok((checked, image))
}

fn checked_mac(mac: &str) -> Done<String> {
    config::parse_mac(mac).map(|_| normalize_mac(mac)).map_err(|_| Refusal::Invalid(format!("{mac:?} is not a light's address")))
}

/// What to tell the page about an error from the config file: what is wrong
/// with the values, or with the file.
fn refusal(e: &anyhow::Error) -> Refusal {
    let text = one_line(e);
    if e.chain().any(|c| c.is::<std::io::Error>()) {
        return Refusal::Failed(text);
    }
    // The part of the chain that says which value; the rest is for the log.
    let cause = e.root_cause().to_string();
    if e.chain().any(|c| c.is::<toml::de::Error>() || c.is::<toml_edit::TomlError>()) {
        // It quotes the line, and that can be the one with the password.
        let place = cause.lines().next().and_then(|l| l.split_once(" at ")).map_or("", |(_, place)| place);
        return Refusal::Invalid(format!("the config file has a mistake: {place}").trim_end_matches([':', ' ']).into());
    }
    Refusal::Invalid(cause)
}

/// Connect to a light that is not ours, and blink it.
async fn blink_stranger(light: &Peripheral, mac: &str, name: &str) -> Result<()> {
    let model = Catalog::builtin().identify(name);
    let (driver, cmd_type) = model.map_or(("auto", 2), |m| (m.driver.as_str(), m.cmd_type));
    let driver = Driver::resolve(driver, Profile::Full, config::parse_mac(mac)?, name, cmd_type);
    let chars = ble::connect_and_verify(light).await?;
    crate::light::blink_power(light, &chars, &driver).await
}

/// Look over the lights in range every [`LOOK_EVERY`] for as long as somebody
/// keeps asking, with the scan held on.
async fn keep_looking(adapter: Adapter, guard: SearchGuard, search: Arc<Mutex<Search>>) {
    let _guard = guard;
    // What has turned out not to be a Neewer light. Asking for a device's name
    // is a round trip to the system, and a busy place has a lot of devices.
    let mut others: HashSet<String> = HashSet::new();
    debug!("looking for new lights for the web page");
    loop {
        let now = Instant::now();
        {
            let mut s = lock(&search);
            s.found.retain(|_, (_, seen)| now.saturating_duration_since(*seen) < NEARBY_FOR);
            if s.asked.is_none_or(|t| now.saturating_duration_since(t) > LOOK_FOR) {
                debug!("nobody is looking for new lights any more");
                return;
            }
        }
        match ble::neewer_in_range(&adapter, &mut others).await {
            Ok(list) => {
                let mut s = lock(&search);
                for (mac, ble_name, signal) in list {
                    let n = nearby(mac.clone(), ble_name, signal);
                    s.found.insert(mac, (n, Instant::now()));
                }
            }
            // The adapter went away, most likely; the bridge deals with that.
            Err(e) => {
                debug!(error = %one_line(&e), "could not look for new lights");
                return;
            }
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

fn nearby(mac: String, ble_name: String, signal: Option<i16>) -> Nearby {
    let model = Catalog::builtin().identify(&ble_name);
    Nearby {
        mac,
        model: model.map(|m| m.name.clone()),
        shape: model.map_or(Shape::Unknown, |m| m.shape()),
        signal,
        profile: model.map_or(Profile::Full, |m| m.profile()).as_str(),
        color: model.is_none_or(|m| m.supports_rgb),
        ble_name,
    }
}

impl Actions for Control {
    fn blink<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(self.blink_ours(mac))
    }

    fn reconnect<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            self.not_updating()?;
            self.tell(mac, LightCmd::Reconnect)?;
            info!(light = %self.label(mac), "reconnecting, as asked on the web page");
            Ok(())
        })
    }

    fn nearby(&self) -> BoxFuture<'_, Done<Vec<Nearby>>> {
        Box::pin(async { self.look() })
    }

    fn blink_nearby<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(self.blink_theirs(mac))
    }

    fn add(&self, new: NewLight) -> BoxFuture<'_, Done> {
        Box::pin(async move {
            // A blink ends by hanging up, which would cut the new light's first link.
            let Ok(_blinking) = tokio::time::timeout(BLINK_LIMIT, self.blinking.lock()).await else {
                return Err(Refusal::Busy("another light is still blinking".into()));
            };
            let entry = self.entry(&new)?;
            let why = format!("{} added", entry.name.as_deref().unwrap_or(&entry.mac));
            self.change(why, move |path| {
                // For `append_light` a missing file is an empty one. Here it is a
                // file somebody has moved, and not to be made up for with this
                // one light.
                Config::load(&path)?;
                config::append_light(&path, &entry)?;
                Config::load(&path)
            })
            .await
        })
    }

    fn edit<'a>(&'a self, mac: &'a str, edit: LightEdit) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            let mac = checked_mac(mac)?;
            let why = format!("{} changed", self.label(&mac));
            self.change(why, move |path| config::edit_light(&path, &mac, &edit)).await
        })
    }

    fn remove<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            let mac = checked_mac(mac)?;
            let why = format!("{} removed", self.label(&mac));
            self.change(why, move |path| config::remove_light(&path, &mac)).await
        })
    }

    fn update(&self, upload: Upload) -> BoxFuture<'_, Done<Checked>> {
        Box::pin(self.update(upload))
    }

    fn restart(&self) -> BoxFuture<'_, Done> {
        Box::pin(self.change("restarted from the web page".into(), |path| Config::load(&path)))
    }

    fn can_reset(&self) -> bool {
        cfg!(target_os = "linux")
    }

    fn reset_bluetooth(&self) -> BoxFuture<'_, Done> {
        Box::pin(self.reset())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "# mine\n[web]\nport = 9000\n\n[[lights]]\nmac = \"AA:BB:CC:DD:EE:01\"\nname = \"Desk\"\nprofile = \"rgb\"\nuniverse = 0\naddress = 1\n";
    const A: &str = "AA:BB:CC:DD:EE:01";
    const B: &str = "AA:BB:CC:DD:EE:02";

    struct Rig {
        control: Arc<Control>,
        path: PathBuf,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
        }
    }

    fn rig(name: &str) -> Rig {
        let dir = std::env::temp_dir().join(format!("neewer-bridge-control-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, CONFIG).unwrap();
        let cfg = Config::load(&path).unwrap();
        let status = Arc::new(Status::default());
        let lights: Vec<_> = cfg.lights.iter().map(|l| (l.clone(), l.name.clone().unwrap())).collect();
        status.set_lights(&lights, Instant::now());
        Rig { control: Control::new(Some(path.clone()), status, cfg.web), path }
    }

    fn new_light(mac: &str, address: u16) -> NewLight {
        NewLight { mac: mac.into(), name: " Shelf ".into(), universe: 0, address, profile: "rgb".into() }
    }

    async fn order(c: &Control) -> Option<Order> {
        tokio::time::timeout(Duration::from_millis(50), c.ordered()).await.ok()
    }

    #[tokio::test]
    async fn a_change_is_written_and_leaves_an_order() {
        let r = rig("change");
        assert!(order(&r.control).await.is_none());
        r.control.add(new_light("aa-bb-cc-dd-ee-02", 6)).await.unwrap();
        let o = order(&r.control).await.expect("an order");
        assert_eq!((o.cfg.lights.len(), o.cfg.lights[1].mac.as_str(), o.cfg.lights[1].name.as_deref()), (2, B, Some("Shelf")));
        assert_eq!(Config::load(&r.path).unwrap().lights.len(), 2);
        assert!(order(&r.control).await.is_none(), "an order is taken once");
        r.control
            .edit(A, LightEdit { name: Some("Key".into()), universe: Some(1), ..LightEdit::default() })
            .await
            .unwrap();
        let o = order(&r.control).await.unwrap();
        assert_eq!((o.cfg.lights[0].name.as_deref(), o.cfg.lights[0].universe), (Some("Key"), 1));
        assert!(std::fs::read_to_string(&r.path).unwrap().starts_with("# mine\n"));
    }

    #[tokio::test]
    async fn orders_that_pile_up_become_one() {
        let r = rig("pile");
        r.control.add(new_light(B, 6)).await.unwrap();
        r.control.remove(A).await.unwrap();
        let o = order(&r.control).await.unwrap();
        assert_eq!(o.cfg.lights.iter().map(|l| l.mac.as_str()).collect::<Vec<_>>(), [B]);
        assert!(order(&r.control).await.is_none());
    }

    #[tokio::test]
    async fn a_config_that_has_gone_is_not_made_up_for_with_one_light() {
        let r = rig("gone");
        std::fs::remove_file(&r.path).unwrap();
        assert!(matches!(r.control.add(new_light(B, 6)).await, Err(Refusal::Failed(_))));
        assert!(!r.path.exists());
        assert!(order(&r.control).await.is_none());
    }

    #[tokio::test]
    async fn a_mistake_in_the_file_is_not_quoted_to_the_page() {
        let r = rig("quote");
        for (text, want) in [
            ("[web]\npassword = hunter2\n", "the config file has a mistake: line 2, column 12"),
            ("[web]\npassword = [\"hunter2\"]\n", "the config file has a mistake: line 2, column 12"),
            ("[web]\nport = \"hunter2\"\n", "the config file has a mistake: line 2, column 8"),
        ] {
            std::fs::write(&r.path, text).unwrap();
            assert_eq!(r.control.restart().await, Err(Refusal::Invalid(want.into())));
            assert!(!format!("{:?}", r.control.remove(A).await).contains("hunter2"));
        }
    }

    #[tokio::test]
    async fn adding_waits_for_a_blink_to_end() {
        let r = rig("blinking");
        let blink = r.control.blinking.lock().await;
        let c = r.control.clone();
        let adding = tokio::spawn(async move { c.add(new_light(B, 6)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!adding.is_finished());
        drop(blink);
        adding.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_order_left_while_someone_waits_wakes_them() {
        let r = rig("wake");
        let c = r.control.clone();
        let waiting = tokio::spawn(async move { c.ordered().await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        r.control.restart().await.unwrap();
        let o = tokio::time::timeout(Duration::from_secs(2), waiting).await.expect("still waiting").unwrap();
        assert_eq!(o.cfg.lights.len(), 1);
    }

    #[tokio::test]
    async fn what_cannot_be_done_is_refused_and_changes_nothing() {
        let r = rig("refuse");
        let c = &r.control;
        assert!(matches!(c.add(new_light("nonsense", 1)).await, Err(Refusal::Invalid(_))));
        assert_eq!(c.add(new_light(A, 1)).await, Err(Refusal::Invalid("it is already in the config".into())));
        assert!(matches!(c.add(new_light(B, 511)).await, Err(Refusal::Invalid(w)) if w.contains("512")));
        assert!(matches!(c.remove(B).await, Err(Refusal::Invalid(w)) if w.contains("is not in")));
        // Nothing is running, so nothing can be done with a light either.
        assert!(matches!(c.reconnect(A).await, Err(Refusal::Busy(_))));
        assert_eq!(c.blink(A).await, Err(Refusal::Busy("Desk is not connected".into())));
        assert!(matches!(c.reset_bluetooth().await, Err(Refusal::Busy(_))));
        assert!(matches!(Actions::nearby(&**c).await, Err(Refusal::Busy(_))));
        assert_eq!(std::fs::read_to_string(&r.path).unwrap(), CONFIG);
        // A file somebody broke by hand is not started over with.
        std::fs::write(&r.path, "lights = 5").unwrap();
        assert!(matches!(c.restart().await, Err(Refusal::Invalid(_))));
        std::fs::remove_file(&r.path).unwrap();
        assert!(matches!(c.restart().await, Err(Refusal::Failed(_))));
        assert!(order(c).await.is_none());
        let homeless = Control::new(None, Arc::new(Status::default()), config::Web::default());
        assert!(matches!(homeless.restart().await, Err(Refusal::Failed(_))));
    }

    fn upload(file: &str, inside: &[u8], start: bool) -> Upload {
        let mut bytes = firmware::tests::program(24_100);
        bytes[9000..9000 + inside.len()].copy_from_slice(inside);
        Upload { mac: A.to_lowercase(), file: file.into(), version: String::new(), bytes, start }
    }

    #[tokio::test]
    async fn firmware_is_looked_at_before_a_light_gets_it() {
        let r = rig("firmware");
        let c = &r.control;
        r.control.status.found(A, "NEEWER-TL21C", Instant::now());
        r.control.status.firmware(A, (0, 1, 3), Instant::now());
        const OWN: &[u8] = b"AT+NAMENEEWER-TL21C\r\n";
        let good = Checked { version: Some("0.1.4".into()), runs: Some("0.1.3".into()), size: 24_100, sure: true, minutes: 2 };
        assert_eq!(c.update(upload("TL21C_V0.1.4.bin", OWN, false)).await, Ok(good.clone()));
        // From afar it takes longer.
        c.status.connected(A, Some(-80), Instant::now());
        assert_eq!(c.update(upload("TL21C_V0.1.4.bin", OWN, false)).await.unwrap().minutes, 4);
        c.status.connected(A, Some(-50), Instant::now());
        // Nothing says so but the name of the file.
        let unmarked = c.update(upload("TL21C_V0.1.4.bin", b"", false)).await;
        assert_eq!(unmarked, Ok(Checked { sure: false, ..good.clone() }));
        // The version somebody typed goes before the one in the name.
        let typed = Upload { version: " 1.2.3 ".into(), ..upload("TL21C_V0.1.4.bin", OWN, false) };
        assert_eq!(c.update(typed).await.unwrap().version.as_deref(), Some("1.2.3"));
        assert_eq!(c.update(upload("app.bin", OWN, false)).await, Ok(Checked { version: None, ..good }));

        let no = |r: Done<Checked>| match r.unwrap_err() {
            Refusal::Invalid(why) => why,
            other => panic!("{other:?}"),
        };
        for start in [false, true] {
            let other = c.update(upload("TL21C_V0.1.4.bin", b"NW-20240047&\0", start)).await;
            assert_eq!(no(other), "that file is for the TL120C (NW-20240047), this light is a TL21C");
            let short = Upload { bytes: vec![0; 40], ..upload("TL21C_V0.1.4.bin", OWN, start) };
            assert!(no(c.update(short).await).contains("no firmware"));
            let typed = Upload { version: "new".into(), ..upload("TL21C_V0.1.4.bin", OWN, start) };
            assert_eq!(no(c.update(typed).await), "a version looks like 1.2.3");
        }
        assert_eq!(no(c.update(upload("app.bin", OWN, true)).await), "say which version it is");
        let stranger = Upload { mac: B.into(), ..upload("TL21C_V0.1.4.bin", OWN, false) };
        assert!(matches!(c.update(stranger).await, Err(Refusal::Unknown(_))));
    }

    #[tokio::test]
    async fn an_update_wants_a_steady_link_and_no_company() {
        let r = rig("updating");
        let (c, status) = (&r.control, r.control.status.clone());
        let now = Instant::now();
        let start = || c.update(upload("TL21C_V0.1.4.bin", b"NEEWER-TL21C\0", true));
        let busy = |r: Done<Checked>| match r.unwrap_err() {
            Refusal::Busy(why) => why,
            other => panic!("{other:?}"),
        };
        status.found(A, "NEEWER-TL21C", now);
        assert_eq!(busy(start().await), "Desk is not connected");
        status.connected(A, None, now);
        assert_eq!(busy(start().await), "Desk has only just connected, try again in a moment");

        // While a light is being sent its firmware, nothing gets in its way.
        status.update_begins(A, "x.bin", (0, 1, 4), 1000, now);
        let wait = "wait until Desk has its new firmware";
        assert_eq!(busy(start().await), wait);
        let refused = |r: Done| assert_eq!(r, Err(Refusal::Busy(wait.into())));
        refused(c.add(new_light(B, 6)).await);
        refused(c.edit(A, LightEdit { name: Some("Key".into()), ..LightEdit::default() }).await);
        refused(c.remove(A).await);
        refused(c.restart().await);
        refused(c.reconnect(A).await);
        refused(c.reset_bluetooth().await);
        refused(c.blink(A).await);
        assert_eq!(std::fs::read_to_string(&r.path).unwrap(), CONFIG);
        assert!(order(c).await.is_none());
        // It is over, one way or the other.
        status.update_ends(A, Err("x"), now);
        c.restart().await.unwrap();
    }

    #[tokio::test]
    async fn a_mailbox_holds_one_thing_and_gives_it_out_once() {
        let m = Arc::new(Mailbox::default());
        let next = |m: &Arc<Mailbox>| {
            let m = m.clone();
            async move { tokio::time::timeout(Duration::from_millis(50), m.next()).await.ok() }
        };
        assert!(next(&m).await.is_none());
        assert!(m.put(LightCmd::Reconnect));
        assert!(!m.put(LightCmd::Reconnect), "one at a time");
        assert!(matches!(next(&m).await, Some(LightCmd::Reconnect)));
        assert!(next(&m).await.is_none(), "taken once");
        // What is thrown away wakes nobody, and its question is closed.
        let (tx, rx) = oneshot::channel();
        assert!(m.put(LightCmd::Blink(tx)));
        m.clear();
        assert!(rx.await.is_err());
        assert!(next(&m).await.is_none());
        // Somebody who is already waiting gets it at once.
        let waiting = tokio::spawn(next(&m));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(m.put(LightCmd::Reconnect));
        assert!(waiting.await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_pages_own_settings_follow_the_file() {
        let r = rig("web");
        let mut web = r.control.web_settings();
        assert_eq!(web.borrow_and_update().port, 9000);
        r.control.restart().await.unwrap();
        assert!(!web.has_changed().unwrap(), "nothing about them changed");
        std::fs::write(&r.path, CONFIG.replace("port = 9000", "port = 9001\npassword = \"x\"")).unwrap();
        r.control.restart().await.unwrap();
        assert!(web.has_changed().unwrap());
        assert_eq!((web.borrow().port, web.borrow().password.as_str()), (9001, "x"));
    }

    #[tokio::test]
    async fn a_search_ends_with_the_run_it_belongs_to() {
        let r = rig("search");
        let task = tokio::spawn(std::future::pending::<()>());
        lock(&r.control.search).task = Some(task.abort_handle());
        assert!(lock(&r.control.search).is_running());
        r.control.set_handle(None);
        assert!(!lock(&r.control.search).is_running(), "the next question can start another");
        assert!(tokio::time::timeout(Duration::from_secs(2), task).await.expect("still looking").is_err());
    }

    #[test]
    fn a_new_light_gets_what_its_model_needs() {
        let n = nearby("X".into(), "NW-20240047&00000000".into(), Some(-50));
        assert_eq!((n.model.as_deref(), n.shape, n.profile, n.color), (Some("TL120C"), Shape::Tube, "advanced", true));
        let n = nearby("X".into(), "NEEWER-NEW THING".into(), None);
        assert_eq!((n.model, n.shape, n.profile, n.color), (None, Shape::Unknown, "full", true));

        let r = rig("model");
        lock(&r.control.search).found.insert(
            B.into(),
            (nearby(B.into(), "NEEWER-TL21C".into(), Some(-50)), Instant::now()),
        );
        let e = r.control.entry(&new_light(B, 6)).unwrap();
        assert_eq!((e.driver.as_str(), e.cct_min, e.cct_max, e.cmd_type), ("classic", 25, 85, 1));
    }
}
