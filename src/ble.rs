//! BLE layer (btleplug). Milestone 1-2 scope: discover Neewer lights, confirm
//! the peripheral address is the real MAC, connect, verify the Neewer GATT
//! profile, and send commands. The per-light actor + connection-health logic
//! (`light.rs`) is built on top of these primitives.
//!
//! Everything here logs verbosely (commands are logged as hex) so that bring-up
//! on real hardware is debuggable.

use anyhow::{bail, Context, Result};
use btleplug::api::{BDAddr, CharPropFlags, Central, Characteristic, Manager as _, Peripheral as _, WriteType};
use btleplug::platform::{Adapter, Manager, Peripheral};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::{normalize_mac, parse_mac};
use crate::protocol::uuids;

/// A discovered BLE device, with the cached fields we care about.
pub struct Found {
    pub name: String,
    pub address: String,
    pub rssi: Option<i16>,
    pub is_neewer: bool,
    pub peripheral: Peripheral,
}

/// Whether a discovered peripheral's address is the MAC we're looking for.
///
/// Compares the six raw address bytes, which is both separator/case-proof and —
/// crucially — **free**. `Peripheral::address()` returns a field the adapter's
/// own device listing already populated, whereas `Peripheral::properties()` is a
/// D-Bus round trip *per device* on BlueZ (`session.get_device_info`). The
/// per-MAC lookups below poll repeatedly over every discovered device, so they
/// must filter on this before asking anything for its properties — see
/// [`find_scanned`].
fn addr_matches(address: BDAddr, target: [u8; 6]) -> bool {
    address.into_inner() == target
}

/// Port of NeewerLite's `isValidPeripheralName` — a heuristic name filter for
/// Neewer lights. Deliberately broad (mirrors upstream); the authoritative
/// binding is still by MAC.
pub fn is_neewer_name(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("nwr")
        || n.contains("neewer")
        || n.contains("nee")
        || n.starts_with("nw-")
        || n.starts_with("nh-")
        || n.starts_with("sl")
}

/// The Neewer GATT UUIDs, parsed once. They used to be re-parsed inside the
/// characteristic-lookup closures, i.e. once per characteristic examined.
static WRITE_UUID: LazyLock<Uuid> =
    LazyLock::new(|| Uuid::parse_str(uuids::WRITE_CHAR).expect("valid write char uuid"));
static NOTIFY_UUID: LazyLock<Uuid> =
    LazyLock::new(|| Uuid::parse_str(uuids::NOTIFY_CHAR).expect("valid notify char uuid"));
static SERVICE_UUID: LazyLock<Uuid> =
    LazyLock::new(|| Uuid::parse_str(uuids::SERVICE).expect("valid service uuid"));

/// Acquire a BLE adapter by `[ble] adapter` selector:
///
/// - `"default"` → first adapter,
/// - a number (`"0"`, `"1"`) → that adapter index (see `adapters` command),
/// - any other string → case-insensitive substring match on the OS info string.
///
/// On a miss it logs the available adapters and falls back to the first.
/// One-shot: builds a fresh platform session each call, which is right for the
/// tool commands. The bridge holds a [`BleStack`] instead, so a restart does not
/// open a new session unless the old one is known to be unusable.
pub async fn acquire_adapter(selector: &str) -> Result<Adapter> {
    let manager = Manager::new().await.context("creating BLE manager")?;
    select_adapter(&manager, selector).await
}

/// The bridge's handle on the platform BLE session, kept across in-process
/// restarts.
///
/// On BlueZ a `Manager` is a D-Bus connection whose reader task btleplug
/// detaches, so a `Manager` that is dropped still keeps its connection open for
/// the life of the process. Creating one per restart would leak a connection
/// each time — and the system bus caps connections per user (256 by default),
/// so a bridge retrying an absent adapter every few minutes would talk itself
/// out of the bus within days. So the session is created once and reused;
/// [`BleStack::rebuild`] discards it only when it is known to be unusable (a
/// poisoned connection — see [`stack_verdict`]), where a fresh one is the fix.
///
/// Discarding one did leak its connection all the same: on 2026-12-09 the
/// bridge held 33 of them after a week of the D-Bus trips that unanswered
/// connects caused (see [`connect_and_verify`]). So on Linux the session's own
/// socket is noted when it is opened, and shut when the session is replaced
/// (see `session_socket`): the bus then drops the connection, and with it any
/// replies it was still owed.
pub struct BleStack {
    manager: Option<Manager>,
    socket: Option<SessionSocket>,
}

impl BleStack {
    pub fn new() -> Self {
        Self { manager: None, socket: None }
    }

    /// Open the session if there is none.
    async fn ensure(&mut self) -> Result<&Manager> {
        if self.manager.is_none() {
            let (manager, socket) = open_session().await?;
            self.manager = Some(manager);
            self.socket = socket;
        }
        Ok(self.manager.as_ref().expect("just created"))
    }

    /// Select the adapter (see [`acquire_adapter`]) on the shared session,
    /// creating the session on first use or after a [`BleStack::rebuild`].
    pub async fn adapter(&mut self, selector: &str) -> Result<Adapter> {
        let manager = self.ensure().await?;
        select_adapter(manager, selector).await
    }

    /// Discard the session so the next [`BleStack::adapter`] opens a new one,
    /// and close its bus connection where it is known (Linux).
    pub fn rebuild(&mut self) {
        self.manager = None;
        if let Some(socket) = self.socket.take() {
            close_session(socket);
        }
    }

    /// The shared session, once [`BleStack::adapter`] has opened it — a clone,
    /// which shares the session rather than opening another.
    pub fn manager(&self) -> Option<Manager> {
        self.manager.clone()
    }

    /// How many adapters the platform lists right now, on the shared session
    /// (opened if needed). The supervisor polls this while it waits for an
    /// adapter to come back.
    pub async fn adapter_count(&mut self) -> Result<usize> {
        let manager = self.ensure().await?;
        Ok(manager.adapters().await.context("listing BLE adapters")?.len())
    }
}

#[cfg(target_os = "linux")]
type SessionSocket = session_socket::Sock;
/// Nothing to note: only BlueZ's sessions are bus connections.
#[cfg(not(target_os = "linux"))]
#[allow(dead_code)] // never made: there is nothing to note
struct SessionSocket;

/// Open a platform session, noting which bus socket it uses (Linux): the one
/// socket to the system bus that appeared while it opened. Anything else (none,
/// or two because another connection opened at the same moment) leaves it
/// unknown, and that session's connection is simply not closed when replaced,
/// as before 1.11.2.
async fn open_session() -> Result<(Manager, Option<SessionSocket>)> {
    #[cfg(target_os = "linux")]
    {
        let before = session_socket::bus_sockets();
        let manager = Manager::new().await.context("creating BLE manager")?;
        let socket = match (before, session_socket::bus_sockets()) {
            (Ok(before), Ok(after)) => session_socket::new_one(&before, &after),
            (Err(e), _) | (_, Err(e)) => {
                debug!(error = %e, "cannot list the process's bus connections");
                None
            }
        };
        if socket.is_none() {
            debug!("cannot tell which bus connection the new BLE session uses; it stays open if the session is replaced");
        }
        Ok((manager, socket))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok((Manager::new().await.context("creating BLE manager")?, None::<SessionSocket>))
    }
}

/// Close a replaced session's bus connection (see [`BleStack`]).
#[cfg(target_os = "linux")]
fn close_session(socket: SessionSocket) {
    match session_socket::shut(socket) {
        Ok(true) => info!("closed the replaced BLE session's D-Bus connection"),
        Ok(false) => debug!("the replaced BLE session's D-Bus connection had already closed"),
        Err(e) => warn!(error = %e, "could not close the replaced BLE session's D-Bus connection; it stays open"),
    }
}

#[cfg(not(target_os = "linux"))]
fn close_session(_socket: SessionSocket) {}

/// Finding and closing a BLE session's own connection to the system bus.
///
/// btleplug gives no handle on the connection, and its reader task (which owns
/// the connection) is detached, so the session cannot be closed through any
/// API. Its socket can: shutting it down makes the bus daemon drop the
/// connection, the reader sees the end of the stream and finishes, and libdbus
/// does not exit the process over it (dbus-rs turns that off for every
/// connection it opens). The descriptor itself is left for its owner to close.
#[cfg(target_os = "linux")]
mod session_socket {
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::io;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    /// A socket this process holds: its descriptor, and its inode, so a number
    /// the kernel has since handed to something else is never mistaken for it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Sock {
        pub fd: i32,
        pub inode: u64,
    }

    /// libdbus's system bus when the environment names none.
    const DEFAULT_SYSTEM_BUS: &str = "/var/run/dbus/system_bus_socket";

    /// The system bus socket's path, from `DBUS_SYSTEM_BUS_ADDRESS` if it is
    /// set (`unix:path=/run/dbus/system_bus_socket`, maybe with more keys after
    /// a `,` and more addresses after a `;`; the first is the one used).
    /// `None` for an address that is not a socket path. Pure.
    pub fn bus_path(address: Option<&str>) -> Option<PathBuf> {
        let Some(address) = address else { return Some(PathBuf::from(DEFAULT_SYSTEM_BUS)) };
        let first = address.split(';').next()?;
        let keys = first.strip_prefix("unix:")?;
        keys.split(',').find_map(|kv| kv.strip_prefix("path=")).map(PathBuf::from)
    }

    /// The inode in a `/proc/self/fd` link such as `socket:[123456]`. Pure.
    pub fn socket_inode(link: &str) -> Option<u64> {
        link.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
    }

    /// The one socket in `after` that is not in `before`, if there is exactly
    /// one. Pure.
    pub fn new_one(before: &HashSet<Sock>, after: &HashSet<Sock>) -> Option<Sock> {
        let mut new = after.difference(before);
        let one = *new.next()?;
        new.next().is_none().then_some(one)
    }

    /// Every socket this process holds that is connected to the system bus.
    pub fn bus_sockets() -> io::Result<HashSet<Sock>> {
        let bus = bus_path(std::env::var("DBUS_SYSTEM_BUS_ADDRESS").ok().as_deref())
            .ok_or_else(|| io::Error::other("the system bus address is not a socket path"))?;
        let bus = file_id(&bus)?;
        let mut found = HashSet::new();
        for entry in std::fs::read_dir("/proc/self/fd")? {
            let Ok(entry) = entry else { continue };
            let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
            // Gone since the listing, or not a socket.
            let Ok(link) = std::fs::read_link(entry.path()) else { continue };
            let Some(inode) = link.to_str().and_then(socket_inode) else { continue };
            if peer_path(fd).is_some_and(|peer| file_id(&peer).is_ok_and(|id| id == bus)) {
                found.insert(Sock { fd, inode });
            }
        }
        Ok(found)
    }

    fn file_id(path: &Path) -> io::Result<(u64, u64)> {
        let meta = std::fs::metadata(path)?;
        Ok((meta.dev(), meta.ino()))
    }

    /// The path a Unix socket is connected to; `None` for any other socket, an
    /// unnamed peer or an abstract one.
    fn peer_path(fd: i32) -> Option<PathBuf> {
        // SAFETY: an all-zero `sockaddr_un` is a valid value of the type.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        // SAFETY: `addr` is a live, exclusively borrowed buffer and `len` holds
        // its size, which is what getpeername(2) fills and updates.
        let rc = unsafe { libc::getpeername(fd, &mut addr as *mut libc::sockaddr_un as *mut libc::sockaddr, &mut len) };
        if rc < 0 || addr.sun_family != libc::AF_UNIX as libc::sa_family_t {
            return None;
        }
        let path_len = (len as usize).saturating_sub(std::mem::size_of::<libc::sa_family_t>());
        let bytes: Vec<u8> = addr.sun_path[..path_len.min(addr.sun_path.len())]
            .iter()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        (!bytes.is_empty()).then(|| PathBuf::from(OsString::from_vec(bytes)))
    }

    /// Whether descriptor `s.fd` is still the socket `s` was.
    fn still_held(s: Sock) -> bool {
        std::fs::read_link(format!("/proc/self/fd/{}", s.fd))
            .ok()
            .and_then(|link| link.to_str().and_then(socket_inode))
            == Some(s.inode)
    }

    /// Shut `s` down, ending the bus connection on it. Returns whether it was
    /// still there to shut.
    pub fn shut(s: Sock) -> io::Result<bool> {
        if !still_held(s) {
            return Ok(false);
        }
        // SAFETY: shutdown(2) on a descriptor this process holds and that is
        // still the socket noted (checked just above). It closes nothing.
        if unsafe { libc::shutdown(s.fd, libc::SHUT_RDWR) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(true)
    }
}

/// No Bluetooth adapter can be used right now: the platform lists none, or it
/// cannot be asked at all (on Linux, bluetoothd not running). A type of its own
/// so the bridge's supervisor can tell "wait for an adapter to appear" from a
/// crash it should back off from — see [`is_no_adapter`].
#[derive(Debug)]
pub enum NoAdapter {
    /// The platform lists no adapter.
    None,
    /// The adapter list could not be read.
    Unlisted(btleplug::Error),
}

impl std::fmt::Display for NoAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NoAdapter::None => "no Bluetooth adapter found — is Bluetooth enabled?",
            NoAdapter::Unlisted(_) => "listing BLE adapters",
        })
    }
}

impl std::error::Error for NoAdapter {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            NoAdapter::None => None,
            NoAdapter::Unlisted(e) => Some(e),
        }
    }
}

/// Whether an error is (or wraps) a [`NoAdapter`].
pub fn is_no_adapter(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| cause.is::<NoAdapter>())
}

impl Default for BleStack {
    fn default() -> Self {
        Self::new()
    }
}

/// The selector logic behind [`acquire_adapter`], on an existing session.
async fn select_adapter(manager: &Manager, selector: &str) -> Result<Adapter> {
    let adapters = manager.adapters().await.map_err(NoAdapter::Unlisted)?;
    let count = adapters.len();
    debug!(adapters = count, "enumerated BLE adapters");
    if count == 0 {
        return Err(NoAdapter::None.into());
    }

    // Resolve the per-adapter info strings up front (used for index/substring
    // matching and for the diagnostic listing).
    let mut infos = Vec::with_capacity(count);
    for a in &adapters {
        infos.push(a.adapter_info().await.unwrap_or_else(|_| "<unknown>".into()));
    }

    if selector != "default" {
        // 1) Numeric selector => adapter index (as printed by `adapters` / on a
        //    mismatch). Lets users pick deterministically when info strings clash.
        if let Ok(idx) = selector.parse::<usize>() {
            if let Some(a) = adapters.get(idx) {
                info!(index = idx, adapter = %infos[idx], "selected BLE adapter (by index)");
                return Ok(a.clone());
            }
            warn!(selector, count, "adapter index out of range; falling back to first");
        } else {
            // 2) Otherwise, case-insensitive substring match on the info string.
            let needle = selector.to_lowercase();
            for (i, a) in adapters.iter().enumerate() {
                if infos[i].to_lowercase().contains(&needle) {
                    info!(index = i, adapter = %infos[i], "selected BLE adapter (by name)");
                    return Ok(a.clone());
                }
            }
            warn!(selector, "no adapter matched selector; falling back to first");
        }
        // Help the user fix their config: show what IS available.
        for (i, info) in infos.iter().enumerate() {
            warn!(index = i, adapter = %info, "available adapter");
        }
    }

    let adapter = adapters.into_iter().next().unwrap();
    info!(index = 0usize, adapter = %infos[0], total = count, "using BLE adapter");
    Ok(adapter)
}

/// The platform's own id for an adapter — `hci0` on BlueZ — out of the info
/// string [`acquire_adapter`] logs (`hci0 (usb:v1D6Bp0246d0552)`). Needed by
/// the stale-link recovery (`recovery.rs`) to address the adapter directly.
pub fn adapter_id_from_info(info: &str) -> String {
    info.split_whitespace().next().unwrap_or_default().to_string()
}

/// [`adapter_id_from_info`] for a live adapter; empty if the info can't be read.
pub async fn adapter_id(adapter: &Adapter) -> String {
    adapter
        .adapter_info()
        .await
        .map(|info| adapter_id_from_info(&info))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Adapter presence — is the adapter the bridge is using still there at all?
//
// On 2026-10-14 the rig's USB dongle stopped answering a scan command, the
// kernel reset it, and it came back as `hci1`. The bridge kept addressing the
// vanished `hci0` for 12 h 40 min: every scan failed, every light sat "not
// discovered", and the stack watchdog never fired, because the peripheral
// listing each missing light polls still SUCCEEDS against a vanished adapter —
// on BlueZ it is one listing of every object bluetoothd holds, filtered by
// adapter path, so a gone adapter is just an empty list. Nothing that goes
// through the old handle can notice; asking the platform whether the adapter
// is still listed can.
// ---------------------------------------------------------------------------

/// How long the adapter the bridge is using may be missing before the bridge
/// gives up on it and restarts on whatever adapter is present. Long enough to
/// ride out a bluetoothd restart (its objects vanish for a second or two),
/// short enough that a re-enumerated dongle is picked up within half a minute.
pub const ADAPTER_GONE_AFTER: Duration = Duration::from_secs(15);
/// Upper bound on each platform call in one presence check.
pub const PRESENCE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the platform says about the adapter the bridge is using.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterPresence {
    Present,
    /// The platform answered, and does not list it.
    Gone,
    /// The platform could not say (daemon down, frozen, or the listing was
    /// incomplete). Never treated as gone.
    Unknown(String),
}

/// Judge presence from the platform's adapter list. Each entry is a listed
/// adapter's id, or `None` if that adapter could not be identified — in which
/// case it might be ours, so the answer is `Unknown` rather than `Gone`. Pure.
fn presence_in(id: &str, listed: &[Option<String>]) -> AdapterPresence {
    if listed.iter().flatten().any(|l| l == id) {
        AdapterPresence::Present
    } else if listed.iter().any(Option::is_none) {
        AdapterPresence::Unknown("a listed adapter could not be identified".into())
    } else {
        AdapterPresence::Gone
    }
}

/// Check whether `adapter` (platform id `id`, e.g. `hci0`) still exists.
///
/// Asks the adapter itself first, which is one small call and answers the
/// common case. Only if the platform ANSWERS that with an error is the adapter
/// list consulted — no answer at all means the platform is unresponsive (a
/// frozen bluetoothd), which is the stack watchdog's business, not evidence
/// that the adapter is gone. On WinRT and CoreBluetooth btleplug answers the
/// first call locally and always succeeds, so this is in effect a BlueZ check;
/// that also keeps CoreBluetooth's adapter listing — which builds a new
/// central manager on every call — from ever being reached.
pub async fn adapter_presence(manager: &Manager, adapter: &Adapter, id: &str) -> AdapterPresence {
    let own_error = match tokio::time::timeout(PRESENCE_TIMEOUT, adapter.adapter_info()).await {
        Ok(Ok(_)) => return AdapterPresence::Present,
        Ok(Err(e)) => e,
        Err(_) => {
            return AdapterPresence::Unknown(format!("the adapter did not answer within {PRESENCE_TIMEOUT:?}"))
        }
    };
    if id.is_empty() {
        return AdapterPresence::Unknown(format!("the adapter's id is unknown ({own_error})"));
    }
    let listed = async {
        let mut ids = Vec::new();
        for a in manager.adapters().await? {
            ids.push(a.adapter_info().await.ok().map(|info| adapter_id_from_info(&info)));
        }
        Ok::<_, btleplug::Error>(ids)
    };
    match tokio::time::timeout(PRESENCE_TIMEOUT, listed).await {
        Ok(Ok(ids)) => presence_in(id, &ids),
        Ok(Err(e)) => AdapterPresence::Unknown(format!("{own_error}; listing adapters failed too: {e}")),
        Err(_) => AdapterPresence::Unknown(format!("listing adapters did not finish within {PRESENCE_TIMEOUT:?}")),
    }
}

/// What one presence observation means. See [`GoneTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoneEdge {
    /// Nothing to act on or report.
    Steady,
    /// First sighting of the adapter missing.
    Vanished,
    /// Listed again, after being missing for `after`.
    Returned { after: Duration },
    /// Missing for at least the limit — give up on it.
    Confirmed { gone_for: Duration },
}

/// Turns presence observations into edges. The adapter counts as gone only
/// after a run of `Gone` answers with no `Present` in between lasting the
/// limit; `Unknown` neither starts nor ends a run. Pure — `now` is an input.
#[derive(Debug, Default)]
pub struct GoneTracker {
    since: Option<Instant>,
}

impl GoneTracker {
    pub fn observe(&mut self, presence: &AdapterPresence, now: Instant, limit: Duration) -> GoneEdge {
        match presence {
            AdapterPresence::Present => match self.since.take() {
                Some(t) => GoneEdge::Returned { after: now.saturating_duration_since(t) },
                None => GoneEdge::Steady,
            },
            AdapterPresence::Unknown(_) => GoneEdge::Steady,
            AdapterPresence::Gone => match self.since {
                None => {
                    self.since = Some(now);
                    GoneEdge::Vanished
                }
                Some(t) => {
                    let gone_for = now.saturating_duration_since(t);
                    if gone_for >= limit {
                        GoneEdge::Confirmed { gone_for }
                    } else {
                        GoneEdge::Steady
                    }
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Stack health — is the platform BLE session usable at all?
//
// Four days of a dark fleet taught the lesson this exists for: every BLE call
// from the bridge's D-Bus connection can be refused, permanently, while the
// process stays up and every actor keeps retrying (see recovery.rs for how the
// connection got that way). Per-light retries can never notice that, because
// each one only sees its own failure. So the shared primitives below report
// every outcome here, and the bridge's watchdog turns "nothing has worked for
// a long time" (or the exact poisoned-connection error) into a restart.
// ---------------------------------------------------------------------------

/// "Not set" sentinel for the millisecond timestamps below.
const UNSET: u64 = u64::MAX;

/// How long the stack may fail continuously — no successful call at all — before
/// the watchdog declares it dead. Longer than the ~95 s an adapter that is
/// unplugged and re-plugged has been seen to take to come back on its own.
pub const STACK_DEAD_AFTER: Duration = Duration::from_secs(120);

struct StackHealth {
    started: Instant,
    /// When a shared BLE call last succeeded (ms since `started`).
    last_ok_ms: AtomicU64,
    /// When the current run of consecutive failures began, if one is running.
    streak_start_ms: AtomicU64,
    /// The exact poisoned-connection error has been seen.
    poisoned: AtomicBool,
}

static STACK: LazyLock<StackHealth> = LazyLock::new(|| StackHealth {
    started: Instant::now(),
    last_ok_ms: AtomicU64::new(UNSET),
    streak_start_ms: AtomicU64::new(UNSET),
    poisoned: AtomicBool::new(false),
});

fn now_ms() -> u64 {
    STACK.started.elapsed().as_millis() as u64
}

/// A shared BLE call succeeded.
pub fn note_ok() {
    STACK.last_ok_ms.store(now_ms(), Ordering::Relaxed);
    STACK.streak_start_ms.store(UNSET, Ordering::Relaxed);
}

/// A shared BLE call failed. Opens a failure streak if none is running, and
/// latches the poisoned flag if this is the D-Bus pending-reply refusal.
pub fn note_error(e: &anyhow::Error) {
    let _ = STACK.streak_start_ms.compare_exchange(UNSET, now_ms(), Ordering::Relaxed, Ordering::Relaxed);
    if is_bus_poisoned(e) {
        STACK.poisoned.store(true, Ordering::Relaxed);
    }
}

/// Forget everything — called when the bridge (re)starts its BLE session.
pub fn reset_stack_health() {
    STACK.last_ok_ms.store(UNSET, Ordering::Relaxed);
    STACK.streak_start_ms.store(UNSET, Ordering::Relaxed);
    STACK.poisoned.store(false, Ordering::Relaxed);
}

/// Whether an error is dbus-daemon refusing a call because this connection has
/// reached its cap of un-answered method calls (`max_replies_per_connection`,
/// 128 on the system bus). Once that happens no call from the connection can
/// ever succeed again — the platform session is poisoned and must be replaced.
pub fn is_bus_poisoned(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        let s = cause.to_string();
        s.contains("maximum number of pending replies") || s.contains("LimitsExceeded")
    })
}

/// The watchdog's reading of the stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackVerdict {
    Healthy,
    /// The poisoned-connection error was seen: replace the session now.
    Poisoned,
    /// Nothing has succeeded for at least [`STACK_DEAD_AFTER`].
    Dead { failing_for: Duration },
}

/// Decide the verdict. Pure — `now`, the timestamps and the flag are inputs, so
/// the rule is testable without a clock or an adapter. A run of failures counts
/// only when it is at least `dead_after` long AND no call has succeeded inside
/// that window (a success ends the run anyway, so the second condition guards
/// against an ordering race between two callers).
fn verdict(now_ms: u64, last_ok_ms: u64, streak_start_ms: u64, poisoned: bool, dead_after: Duration) -> StackVerdict {
    if poisoned {
        return StackVerdict::Poisoned;
    }
    if streak_start_ms == UNSET {
        return StackVerdict::Healthy;
    }
    let failing_for_ms = now_ms.saturating_sub(streak_start_ms);
    let since_ok_ms = if last_ok_ms == UNSET { u64::MAX } else { now_ms.saturating_sub(last_ok_ms) };
    let limit = dead_after.as_millis() as u64;
    if failing_for_ms >= limit && since_ok_ms >= limit {
        StackVerdict::Dead { failing_for: Duration::from_millis(failing_for_ms) }
    } else {
        StackVerdict::Healthy
    }
}

/// The current verdict on the shared session.
pub fn stack_verdict() -> StackVerdict {
    verdict(
        now_ms(),
        STACK.last_ok_ms.load(Ordering::Relaxed),
        STACK.streak_start_ms.load(Ordering::Relaxed),
        STACK.poisoned.load(Ordering::Relaxed),
        STACK_DEAD_AFTER,
    )
}

/// Report a shared call's outcome to the stack health, passing it through.
fn observed<T>(res: Result<T>) -> Result<T> {
    match &res {
        Ok(_) => note_ok(),
        Err(e) => note_error(e),
    }
    res
}

/// Commands the platform has accepted for delivery, process-wide.
static WRITES_ACCEPTED: AtomicU64 = AtomicU64::new(0);

/// How many commands the platform has accepted for delivery. Accepted is all it
/// means: on BlueZ a write-without-response succeeds once bluetoothd has queued
/// it, so this keeps climbing with a dead controller. Set against the kernel's
/// packet counter, that is what shows a stall (`controller.rs`).
pub fn writes_accepted() -> u64 {
    WRITES_ACCEPTED.load(Ordering::Relaxed)
}

/// Discovery scans the platform has accepted, process-wide.
static DISCOVERY_STARTS: AtomicU64 = AtomicU64::new(0);

/// How many discovery scans the platform has accepted. On BlueZ each one should
/// put commands on the wire to the controller; a run of accepted starts with not
/// one command sent is a host stack whose discovery is stuck (`controller.rs`).
pub fn discovery_starts() -> u64 {
    DISCOVERY_STARTS.load(Ordering::Relaxed)
}

/// Enumerate BLE adapters with their index + OS info string (for `adapters` CLI
/// and so users know what to put in `[ble] adapter`).
pub async fn list_adapters() -> Result<Vec<(usize, String)>> {
    let manager = Manager::new().await.context("creating BLE manager")?;
    let adapters = manager.adapters().await.context("listing BLE adapters")?;
    let mut out = Vec::with_capacity(adapters.len());
    for (i, a) in adapters.iter().enumerate() {
        out.push((i, a.adapter_info().await.unwrap_or_else(|_| "<unknown>".into())));
    }
    Ok(out)
}

/// Scan for `secs` seconds and return everything seen (Neewer or not). Sorted by
/// descending RSSI (strongest first).
pub async fn scan(adapter: &Adapter, secs: u64) -> Result<Vec<Found>> {
    info!(seconds = secs, "starting BLE scan");
    discovery::start(adapter)
        .await
        .context("start_scan failed (check Bluetooth permissions / adapter power)")?;
    tokio::time::sleep(Duration::from_secs(secs)).await;
    // Stop the scan we started before propagating a listing error. A plain `?`
    // here leaked a running scan on this path — the identical bug that was fixed
    // in `find_by_mac` below, for the reason recorded there: a scan left running
    // is exactly the adapter load the bridge's scan coordinator exists to avoid.
    let listed = adapter.peripherals().await.context("listing peripherals");
    let _ = discovery::stop(adapter).await;
    let peripherals = listed?;

    let mut out = Vec::new();
    for p in peripherals {
        match p.properties().await {
            Ok(Some(props)) => {
                let name = props.local_name.unwrap_or_default();
                let address = props.address.to_string();
                let rssi = props.rssi;
                // Definitive: advertises the Neewer service UUID. Fallback: name.
                let advertises_service = props.services.contains(&SERVICE_UUID);
                let is_neewer = advertises_service || is_neewer_name(&name);
                debug!(
                    %address, name = %name, ?rssi, is_neewer, advertises_service,
                    services = ?props.services, "discovered peripheral"
                );
                out.push(Found { name, address, rssi, is_neewer, peripheral: p });
            }
            Ok(None) => debug!("peripheral with no properties; skipping"),
            Err(e) => warn!(error = %e, "failed reading peripheral properties"),
        }
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.rssi.unwrap_or(i16::MIN)));
    info!(found = out.len(), "scan complete");
    Ok(out)
}

/// Scan until a peripheral with the target MAC appears, or `timeout` elapses.
/// More responsive than a fixed-window scan when we already know what we want.
pub async fn find_by_mac(adapter: &Adapter, target_mac: &str, timeout: Duration) -> Result<Peripheral> {
    let target_bytes = parse_mac(target_mac)?;
    let target = normalize_mac(target_mac);
    info!(mac = %target, ?timeout, "looking for light by MAC");
    discovery::start(adapter).await.context("start_scan failed")?;

    let start = Instant::now();
    loop {
        // Stop the scan we started before propagating a listing error - the
        // plain `?` here used to leak a running scan on this path (the other
        // two exits below stop it). Tool commands exit soon after, but a
        // scan left running is exactly the adapter load the bridge's scan
        // coordinator exists to prevent.
        let peripherals = match adapter.peripherals().await.context("listing peripherals") {
            Ok(list) => list,
            Err(e) => {
                let _ = discovery::stop(adapter).await;
                return Err(e);
            }
        };
        for p in peripherals {
            // Address first (a free field read); only the match pays for a
            // properties() call, which on BlueZ is a D-Bus round trip.
            if !addr_matches(p.address(), target_bytes) {
                continue;
            }
            // Read the name while the scan is still up, as the old code did —
            // BlueZ reaps discovered device objects some time after discovery
            // stops, and there is no reason to race it for a log field.
            let name = peripheral_name(&p).await;
            let _ = discovery::stop(adapter).await;
            info!(mac = %target, %name, "found light");
            return Ok(p);
        }
        if start.elapsed() >= timeout {
            let _ = discovery::stop(adapter).await;
            bail!("light {target} not found within {timeout:?} (is it powered on and in range?)");
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

/// Start a discovery scan.
///
/// In the bridge this is driven ONLY by the [`crate::scan`] coordinator, which
/// runs it in duty-cycled bursts while at least one light is disconnected and
/// stops it entirely once the fleet is connected. Do NOT reintroduce an
/// always-on scan: a continuous scan alongside active connections starves the
/// radio on cheap USB controllers (the RTL8761BU test rig logged kernel
/// `LE Set Scan Enable` timeouts until this became on-demand). Light actors find
/// their peripheral among whatever the current burst has discovered
/// ([`find_scanned`]).
///
/// On Linux the scan looks for LE devices only; see [`discovery`].
pub async fn start_scan(adapter: &Adapter) -> Result<()> {
    let started = discovery::start(adapter)
        .await
        .context("start_scan failed (check Bluetooth permissions / adapter power)");
    if started.is_ok() {
        DISCOVERY_STARTS.fetch_add(1, Ordering::Relaxed);
    }
    observed(started)
}

/// Stop the shared scan. Used by the [`crate::scan`] coordinator's duty cycle so
/// the adapter isn't scanning while every light is already connected.
pub async fn stop_scan(adapter: &Adapter) -> Result<()> {
    observed(discovery::stop(adapter).await.context("stop_scan failed"))
}

/// Starting and stopping discovery.
///
/// btleplug's BlueZ backend always asks for `Transport = auto`, which on a
/// dual-mode adapter is interleaved discovery: an LE scan plus a classic
/// Bluetooth inquiry. Every Neewer light is LE only, so the inquiry finds
/// nothing, and it is how the fleet lost its scanning on 2026-11-15: the
/// controller refused an inquiry cancel while the kernel still had an inquiry
/// marked running (Linux forgives that refusal only when it has not), and the
/// kernel's discovery state stuck at "stopping" for 16 days. While that state
/// holds, the kernel runs no background scan, so no light that drops can
/// reconnect.
///
/// So on Linux discovery is started here instead, with `Transport = le`, over a
/// D-Bus connection of the bridge's own. BlueZ ties a discovery to the
/// connection that asked for it (only that connection may stop it), so the
/// connection is kept for the life of the process and replaced only when it
/// stops working. Discovered devices land in BlueZ's object tree as before,
/// where btleplug's listing finds them.
#[cfg(target_os = "linux")]
mod discovery {
    use std::sync::Mutex;
    use std::time::Duration;

    use anyhow::{anyhow, Context, Result};
    use btleplug::platform::Adapter;
    use dbus::arg::{PropMap, Variant};
    use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
    use dbus::blocking::{Connection, Proxy};

    /// Each call normally answers within milliseconds. Shorter than the 30 s
    /// btleplug allows, so a hung daemon is noticed by the same deadline as
    /// before.
    const CALL_TIMEOUT: Duration = Duration::from_secs(10);
    const ADAPTER: &str = "org.bluez.Adapter1";

    static CONNECTION: Mutex<Option<Connection>> = Mutex::new(None);

    /// The filter every scan uses: LE devices only, every advertisement
    /// reported (the default btleplug used too).
    pub(super) fn le_filter() -> PropMap {
        let mut filter = PropMap::new();
        filter.insert("Transport".into(), Variant(Box::new("le".to_string())));
        filter.insert("DuplicateData".into(), Variant(Box::new(true)));
        filter
    }

    /// Errors after which the connection itself cannot be trusted: a reply
    /// that never came (it keeps one of the connection's pending-reply slots
    /// for good), a refusal because those slots ran out, or a dropped
    /// connection. Anything else is BlueZ's answer to the call.
    pub(super) fn connection_unusable(name: Option<&str>) -> bool {
        match name {
            None => true,
            Some(n) => matches!(
                n,
                "org.freedesktop.DBus.Error.NoReply"
                    | "org.freedesktop.DBus.Error.Timeout"
                    | "org.freedesktop.DBus.Error.Disconnected"
                    | "org.freedesktop.DBus.Error.LimitsExceeded"
            ),
        }
    }

    fn describe(e: &dbus::Error) -> anyhow::Error {
        match (e.name(), e.message()) {
            (Some(name), Some(msg)) => anyhow!("{msg} ({name})"),
            (Some(name), None) => anyhow!("{name}"),
            (None, Some(msg)) => anyhow!("{msg}"),
            (None, None) => anyhow!("D-Bus call failed"),
        }
    }

    /// Run `call` against the adapter on the shared connection (opened if
    /// needed), off the async runtime.
    async fn on_adapter<T, F>(adapter: &Adapter, call: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Proxy<'_, &Connection>) -> std::result::Result<T, dbus::Error> + Send + 'static,
    {
        let id = super::adapter_id(adapter).await;
        if id.is_empty() {
            // Its info could not be read: gone, or bluetoothd is down.
            anyhow::bail!("the adapter cannot be reached (is it still there? is bluetoothd running?)");
        }
        let path = crate::recovery::adapter_object_path(&id)?;
        tokio::task::spawn_blocking(move || -> Result<T> {
            let mut held = CONNECTION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if held.is_none() {
                *held = Some(Connection::new_system().context("connecting to the system D-Bus")?);
            }
            let conn = held.as_ref().expect("just opened");
            let proxy = conn.with_proxy("org.bluez", path.as_str(), CALL_TIMEOUT);
            call(&proxy).map_err(|e| {
                if connection_unusable(e.name()) {
                    // Dropping it also ends any discovery BlueZ holds for it.
                    *held = None;
                }
                describe(&e)
            })
        })
        .await
        .context("discovery call task")?
    }

    pub async fn start(adapter: &Adapter) -> Result<()> {
        on_adapter(adapter, |proxy| {
            // BlueZ refuses to start discovery on an adapter that is off;
            // btleplug powered it on first, and so does this.
            proxy.set(ADAPTER, "Powered", true)?;
            proxy.method_call::<(), _, _, _>(ADAPTER, "SetDiscoveryFilter", (le_filter(),))?;
            proxy.method_call::<(), _, _, _>(ADAPTER, "StartDiscovery", ())
        })
        .await
    }

    pub async fn stop(adapter: &Adapter) -> Result<()> {
        on_adapter(adapter, |proxy| proxy.method_call::<(), _, _, _>(ADAPTER, "StopDiscovery", ())).await
    }
}

/// Elsewhere btleplug's own scan is used: WinRT has no classic inquiry to
/// avoid.
#[cfg(not(target_os = "linux"))]
mod discovery {
    use anyhow::Result;
    use btleplug::api::{Central, ScanFilter};
    use btleplug::platform::Adapter;

    pub async fn start(adapter: &Adapter) -> Result<()> {
        Ok(adapter.start_scan(ScanFilter::default()).await?)
    }

    pub async fn stop(adapter: &Adapter) -> Result<()> {
        Ok(adapter.stop_scan().await?)
    }
}

/// Look for a peripheral with `target_mac` among those already discovered by the
/// coordinated scan. Returns `(peripheral, ble_name, rssi)` or `None` if not
/// seen yet.
///
/// Every disconnected light polls this every couple of seconds, so it matches on
/// the cached address ([`addr_matches`]) and asks only the ONE matching
/// peripheral for its properties. Asking every device instead cost a D-Bus round
/// trip per device per poll on BlueZ — with a fleet down in a busy RF
/// environment that is hundreds of round trips every two seconds, on the exact
/// adapter the duty-cycled scan exists to keep unloaded.
///
/// The RSSI is captured HERE, at discovery time, because it is advertisement
/// RSSI: BlueZ clears the property the moment the device connects, so reading it
/// after connect (as the actor used to) yields `None` almost every time now that
/// scanning is on-demand. The discovery-time value is the freshest signal
/// measurement we will ever have for this session.
pub async fn find_scanned(
    adapter: &Adapter,
    target_mac: &str,
) -> Result<Option<(Peripheral, String, Option<i16>)>> {
    let target = parse_mac(target_mac)?;
    // Every disconnected light runs this every FIND_POLL, so it is the stack
    // health's main heartbeat — an empty listing is still a success.
    for p in observed(adapter.peripherals().await.context("listing peripherals"))? {
        if !addr_matches(p.address(), target) {
            continue;
        }
        // Unreadable properties are no reason to discard a peripheral already
        // matched by MAC — that used to make the light invisible and the actor
        // wait forever. An empty name is handled by the caller (it falls back to
        // the configured name for `driver = "auto"` resolution) and the RSSI is
        // diagnostics only.
        let (name, rssi) = match p.properties().await {
            Ok(Some(props)) => (props.local_name.unwrap_or_default(), props.rssi),
            _ => (String::new(), None),
        };
        return Ok(Some((p, name, rssi)));
    }
    Ok(None)
}

/// Find any readable characteristic for use as a non-mutating liveness probe
/// (the connection check in `light.rs`). On Windows that is usually Generic
/// Access's Device Name. On BlueZ it is `None` for every fixture we have: BlueZ
/// keeps Generic Access to itself and does not export it, and everything else
/// these lights expose is write or notify only (checked on all four present
/// lights, 2026-11-03).
pub fn find_readable_char(p: &Peripheral) -> Option<Characteristic> {
    p.characteristics()
        .into_iter()
        .find(|c| c.properties.contains(CharPropFlags::READ))
}

/// Read a characteristic with a timeout — the liveness probe round-trip. Returns
/// `true` if the read completed (link is alive), `false` on error/timeout.
pub async fn probe_read(p: &Peripheral, c: &Characteristic, timeout: Duration) -> bool {
    matches!(tokio::time::timeout(timeout, p.read(c)).await, Ok(Ok(_)))
}

/// Whether btleplug currently believes the peripheral is connected. An error
/// (platform unreachable, device object gone) counts as "not connected".
pub async fn is_connected(p: &Peripheral) -> bool {
    p.is_connected().await.unwrap_or(false)
}

/// [`is_connected`] with the error kept: callers that must tell "the platform
/// says no" from "the platform cannot answer" (the stale-record check in
/// `light.rs`) need the difference.
pub async fn connected_state(p: &Peripheral) -> Result<bool> {
    p.is_connected().await.context("reading the connection state")
}

/// The characteristics needed to talk to a Neewer light.
pub struct NeewerChars {
    pub write: Characteristic,
    pub notify: Option<Characteristic>,
}

/// Upper bound on one `connect()` attempt. Generous: marginal fixtures have been
/// observed taking ~21 s to connect on BlueZ, and BlueZ's own supervision usually
/// errors out around 25–40 s — this only fires if the platform call *hangs*
/// (e.g. a stuck D-Bus operation), which would otherwise stall the light's actor
/// forever while it holds a discovery-scan guard.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
/// Upper bound on service discovery after a successful connect.
pub const DISCOVER_TIMEOUT: Duration = Duration::from_secs(30);

/// How long BlueZ's `Connect` may go unanswered before the attempt counts as
/// failed: what bluez-async allowed before 1.11.2, so a light that cannot
/// connect is retried at the same pace.
#[cfg(target_os = "linux")]
const CONNECT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// `connect()` bounded by [`CONNECT_TIMEOUT`] (skipped if already connected).
async fn connect_bounded(p: &Peripheral) -> Result<()> {
    if p.is_connected().await.unwrap_or(false) {
        return Ok(());
    }
    debug!("connecting…");
    match tokio::time::timeout(CONNECT_TIMEOUT, platform_connect(p)).await {
        Ok(Ok(())) => {
            // A completed connect proves the session works (a FAILED one proves
            // nothing about the session — that is usually the light or the RF).
            note_ok();
            Ok(())
        }
        Ok(Err(e)) => Err(e.context("connect failed")),
        Err(_) => bail!("connect timed out after {CONNECT_TIMEOUT:?} (hung platform BLE call)"),
    }
}

/// Bring the link up.
///
/// On BlueZ, `Connect` goes out on a D-Bus connection of its own first
/// ([`device_call`]). bluetoothd sometimes never answers a `Connect` that fails
/// (the weak TL21C, 2026-12): each such call kept one of the 128 reply slots of
/// the bridge's whole session for good, and every 3 to 10 hours the bus
/// refused the session outright (`pending replies … reached`, 31 times in a
/// week, 126–130 unanswered connects between every two). Closing the private
/// connection returns its slot instead. Once the link is up, btleplug's own
/// connect gets its answer at once (BlueZ answers `Connect` on a connected
/// device straight away) and waits for service discovery as it always did.
#[cfg(target_os = "linux")]
async fn platform_connect(p: &Peripheral) -> Result<()> {
    let path = device_call::object_path(&p.id().to_string())?;
    match device_call::call(path, "Connect", CONNECT_CALL_TIMEOUT).await {
        device_call::Reply::Done => {}
        device_call::Reply::Refused(e) => return Err(e),
        device_call::Reply::NoAnswer => {
            bail!("Timeout waiting for reply (no answer from bluetoothd within {CONNECT_CALL_TIMEOUT:?})")
        }
    }
    // Lost again already: say so rather than have btleplug start a second
    // attempt on the shared session, which is exactly the call that leaks.
    if !p.is_connected().await.unwrap_or(false) {
        bail!("the link dropped as soon as it came up");
    }
    p.connect().await.map_err(anyhow::Error::from)
}

#[cfg(not(target_os = "linux"))]
async fn platform_connect(p: &Peripheral) -> Result<()> {
    Ok(p.connect().await?)
}

/// `Device1` calls that bluetoothd may never answer, each made on a D-Bus
/// connection of its own, opened for the call and closed after it.
///
/// dbus-daemon keeps a slot for every method call that is still owed a reply,
/// 128 per connection, and on the system bus it never gives one up by itself.
/// A call left unanswered on the bridge's shared session therefore cost that
/// session a slot for good; made here, it costs a connection that is closed a
/// moment later, which frees the slot. The recovery steps (`recovery.rs`) and
/// the discovery calls already worked this way.
#[cfg(target_os = "linux")]
mod device_call {
    use std::time::Duration;

    use anyhow::{anyhow, bail, Result};
    use dbus::blocking::Connection;

    /// How a call ended.
    #[derive(Debug)]
    pub enum Reply {
        Done,
        /// BlueZ answered with an error, or the call could not be made.
        Refused(anyhow::Error),
        /// No answer in the time allowed.
        NoAnswer,
    }

    /// The device's object path, from btleplug's id for it on BlueZ
    /// (`hci0/dev_FA_F8_A9_B9_41_1C`). Anything else is refused rather than
    /// turned into a path that might name some other object. Pure.
    pub fn object_path(id: &str) -> Result<String> {
        let Some((adapter, device)) = id.split_once('/') else {
            bail!("unexpected BlueZ device id {id:?}");
        };
        let adapter = crate::recovery::adapter_object_path(adapter)?;
        let well_formed = device
            .strip_prefix("dev_")
            .is_some_and(|mac| mac.len() == 17 && mac.bytes().all(|b| b.is_ascii_hexdigit() || b == b'_'));
        if !well_formed {
            bail!("unexpected BlueZ device id {id:?}");
        }
        Ok(format!("{adapter}/{device}"))
    }

    /// Whether a D-Bus error means no answer came, rather than an answer that
    /// is an error. Pure.
    pub fn no_answer(name: Option<&str>) -> bool {
        matches!(name, Some("org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout"))
    }

    pub async fn call(path: String, method: &'static str, timeout: Duration) -> Reply {
        let joined = tokio::task::spawn_blocking(move || {
            let conn = match Connection::new_system() {
                Ok(conn) => conn,
                Err(e) => return Reply::Refused(anyhow!("connecting to the system D-Bus: {e}")),
            };
            let proxy = conn.with_proxy("org.bluez", path.as_str(), timeout);
            match proxy.method_call::<(), _, _, _>("org.bluez.Device1", method, ()) {
                Ok(()) => Reply::Done,
                Err(e) if no_answer(e.name()) => Reply::NoAnswer,
                // BlueZ's own words, as btleplug showed them before 1.11.2
                // (`le-connection-abort-by-local`).
                Err(e) => Reply::Refused(anyhow!("{}", e.message().or(e.name()).unwrap_or("D-Bus call failed"))),
            }
            // `conn` closes here, and the bus forgets any reply still owed on it.
        })
        .await;
        joined.unwrap_or_else(|e| Reply::Refused(anyhow!("D-Bus call task: {e}")))
    }
}

/// `discover_services()` bounded by [`DISCOVER_TIMEOUT`].
async fn discover_bounded(p: &Peripheral) -> Result<()> {
    match tokio::time::timeout(DISCOVER_TIMEOUT, p.discover_services()).await {
        Ok(res) => res.context("service discovery failed"),
        Err(_) => bail!("service discovery timed out after {DISCOVER_TIMEOUT:?}"),
    }
}

/// Connect, discover services, and locate the Neewer write/notify
/// characteristics. Fails clearly if this isn't a Neewer light. Both platform
/// calls are time-bounded so a hung BLE stack can never stall a light's actor
/// indefinitely (it fails, backs off, and retries like any other error).
pub async fn connect_and_verify(p: &Peripheral) -> Result<NeewerChars> {
    connect_bounded(p).await?;
    debug!("connected; discovering services");
    discover_bounded(p).await?;

    let chars = p.characteristics();
    debug!(count = chars.len(), "discovered characteristics");
    for c in &chars {
        debug!(uuid = %c.uuid, props = ?c.properties, "  characteristic");
    }

    let write = chars
        .iter()
        .find(|c| c.uuid == *WRITE_UUID)
        .cloned()
        .context("Neewer write characteristic (69400002-…) not found — not a Neewer light?")?;
    let notify = chars.iter().find(|c| c.uuid == *NOTIFY_UUID).cloned();
    if notify.is_none() {
        warn!("Neewer notify characteristic (69400003-…) not found; continuing without notifications");
    }
    Ok(NeewerChars { write, notify })
}

/// Upper bound on one GATT write. A write normally completes in milliseconds
/// (write-without-response returns once the platform has queued it). On Linux
/// bluez-async already gives up on every D-Bus call after 30 s; WinRT has no
/// limit at all, so a write it never completed would freeze that light's actor
/// for good: no flush, no probe, no reconnect. Every other platform call here
/// is bounded too (connect, service discovery, disconnect, the probe read).
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Await a platform write, giving up after `limit`. Generic over the future, so
/// the bound is testable without a peripheral.
async fn write_bounded<F, E>(write: F, limit: Duration) -> Result<()>
where
    F: std::future::Future<Output = std::result::Result<(), E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(limit, write).await {
        Ok(res) => res.map_err(anyhow::Error::from),
        Err(_) => bail!("not completed within {limit:?} (hung platform BLE call)"),
    }
}

/// Write a command, choosing write-without-response when the characteristic
/// supports it (low latency, matching the real-time lighting path) and falling
/// back to write-with-response otherwise. Logs the exact bytes. Bounded by
/// [`WRITE_TIMEOUT`].
pub async fn write_command(p: &Peripheral, write: &Characteristic, data: &[u8]) -> Result<()> {
    let wt = if write.properties.contains(CharPropFlags::WRITE_WITHOUT_RESPONSE) {
        WriteType::WithoutResponse
    } else {
        WriteType::WithResponse
    };
    debug!(bytes = %hexstr(data), ?wt, "BLE write");
    write_bounded(p.write(write, data, wt), WRITE_TIMEOUT)
        .await
        .with_context(|| format!("writing command {}", hexstr(data)))?;
    WRITES_ACCEPTED.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Max payload for a single ATT write at the default MTU of 23 (23 − 3 ATT
/// header bytes). Neewer pixel/OTA frames longer than this are rejected as a
/// single write and must be split; the device reassembles them by the frame's
/// header length byte (continuation chunks do NOT re-start with `0x78`).
pub const MAX_ATT_WRITE: usize = 20;

/// Settle time between the fragments of one chunked command (see
/// [`write_command_chunked`]). The device reassembles by the frame's header
/// length byte, and its radio→LED-MCU UART link needs a moment to keep up.
const CHUNK_SETTLE: Duration = Duration::from_millis(10);

/// Write a possibly-oversized command, splitting it into ≤`MAX_ATT_WRITE`-byte
/// GATT writes when needed (for pixel palettes and other long frames). Short
/// frames go out as a single write, identical to [`write_command`].
pub async fn write_command_chunked(p: &Peripheral, write: &Characteristic, data: &[u8]) -> Result<()> {
    if data.len() <= MAX_ATT_WRITE {
        return write_command(p, write, data).await;
    }
    let wt = if write.properties.contains(CharPropFlags::WRITE_WITHOUT_RESPONSE) {
        WriteType::WithoutResponse
    } else {
        WriteType::WithResponse
    };
    debug!(bytes = %hexstr(data), ?wt, "BLE write (chunked)");
    let mut chunks = data.chunks(MAX_ATT_WRITE).peekable();
    while let Some(chunk) = chunks.next() {
        write_bounded(p.write(write, chunk, wt), WRITE_TIMEOUT)
            .await
            .with_context(|| format!("writing chunk of command {}", hexstr(data)))?;
        WRITES_ACCEPTED.fetch_add(1, Ordering::Relaxed);
        // Small settle BETWEEN fragments so the device's reassembler keeps up.
        // Not after the last one — that delay buys nothing and, at flush rates,
        // just eats into the next tick.
        if chunks.peek().is_some() {
            tokio::time::sleep(CHUNK_SETTLE).await;
        }
    }
    Ok(())
}

/// Write one OTA logical frame (`0x96` header or `0x97`/`0xCF` block), fragmenting
/// it into ≤[`MAX_ATT_WRITE`]-byte GATT writes exactly as the device expects (it
/// reassembles by the frame's header length byte).
///
/// Unlike [`write_command_chunked`] this prefers **write-WITH-response** per chunk
/// when the characteristic supports it, so every fragment is ATT-acknowledged
/// before the next — the reliability that a firmware flash wants. It falls back to
/// write-without-response for chars that only advertise that. The block-level
/// device ACK (`0x06`) is the primary flow-control; this just makes each block's
/// bytes land intact. `chunk_delay` spaces fragments (small, e.g. 4–8 ms).
pub async fn write_ota_frame(
    p: &Peripheral,
    write: &Characteristic,
    data: &[u8],
    chunk_delay: Duration,
) -> Result<()> {
    let wt = if write.properties.contains(CharPropFlags::WRITE) {
        WriteType::WithResponse
    } else {
        WriteType::WithoutResponse
    };
    for chunk in data.chunks(MAX_ATT_WRITE) {
        write_bounded(p.write(write, chunk, wt), WRITE_TIMEOUT)
            .await
            .with_context(|| format!("writing OTA fragment of {}", hexstr(data)))?;
        if !chunk_delay.is_zero() {
            tokio::time::sleep(chunk_delay).await;
        }
    }
    Ok(())
}

/// A stream of inbound notification frames from a peripheral.
pub type NotifyStream = std::pin::Pin<Box<dyn futures::Stream<Item = btleplug::api::ValueNotification> + Send>>;

/// Subscribe to the notify characteristic and return the notification stream, so a
/// caller (the per-light actor) can decode status replies inline in its select loop.
pub async fn subscribe_notify(p: &Peripheral, notify: &Characteristic) -> Result<NotifyStream> {
    p.subscribe(notify).await.context("subscribe to notify char")?;
    let stream = p.notifications().await.context("opening notification stream")?;
    Ok(stream)
}

/// Subscribe to the notify characteristic and spawn a background task that logs
/// every inbound frame as hex, plus a decoded summary when we recognise the reply
/// (battery/temp/version/state) — useful for reverse-engineering / the `test` probes.
pub async fn spawn_notify_logger(p: &Peripheral, notify: &Characteristic) -> Result<()> {
    let mut stream = subscribe_notify(p, notify).await?;
    tokio::spawn(async move {
        use futures::StreamExt;
        while let Some(n) = stream.next().await {
            match crate::protocol::replies::parse(&n.value) {
                Some(reply) => info!(uuid = %n.uuid, data = %hexstr(&n.value), decoded = %reply.summary(), "BLE notify"),
                None => info!(uuid = %n.uuid, data = %hexstr(&n.value), "BLE notify"),
            }
        }
        debug!("notification stream ended");
    });
    Ok(())
}

/// One characteristic's identity + value, for the `inspect` diagnostic.
pub struct CharInfo {
    pub uuid: String,
    pub props: String,
    pub value: Option<Vec<u8>>,
}

/// Connect, discover services, and read every readable characteristic — a
/// generic GATT dump for identifying unknown / non-standard lights.
pub async fn inspect(p: &Peripheral) -> Result<Vec<CharInfo>> {
    connect_bounded(p).await?;
    discover_bounded(p).await?;
    let mut out = Vec::new();
    for c in p.characteristics() {
        let value = if c.properties.contains(CharPropFlags::READ) {
            p.read(&c).await.ok()
        } else {
            None
        };
        out.push(CharInfo {
            uuid: c.uuid.to_string(),
            props: format!("{:?}", c.properties),
            value,
        });
    }
    Ok(out)
}

/// The most recent advertisement RSSI for this peripheral (dBm), if known.
///
/// This is **advertisement** RSSI (btleplug exposes no on-demand connected-link
/// RSSI read). It's only refreshed while a discovery scan sees the
/// device advertise — and on BlueZ the property is **cleared the moment the
/// device connects**, so on a connected light this is typically `None` now that
/// scanning is on-demand. Callers that want a per-session signal number should
/// use the value [`find_scanned`] captured at discovery time (the actor does).
/// Good for signal-strength diagnostics, NOT for liveness. Always `None` on
/// macOS/CoreBluetooth.
pub async fn rssi(p: &Peripheral) -> Option<i16> {
    p.properties().await.ok().flatten().and_then(|pr| pr.rssi)
}

/// The peripheral's advertised local name (empty if unavailable).
pub async fn peripheral_name(p: &Peripheral) -> String {
    p.properties()
        .await
        .ok()
        .flatten()
        .and_then(|pr| pr.local_name)
        .unwrap_or_default()
}

/// Upper bound on one `disconnect()` call. A disconnect the platform CAN
/// perform completes in well under three seconds on BlueZ (its own disconnect
/// timer is 2 s); one it never answers is the signature of a stale device
/// record (recovery.rs), and the library's own 30 s timeout would just make the
/// actor wait three times longer to learn the same thing.
pub const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How a bounded disconnect ended.
#[derive(Debug)]
pub enum DisconnectOutcome {
    Done,
    /// The platform answered with an error (already gone, adapter off, …).
    /// Harmless for a best-effort release; logged at debug by callers.
    Failed(anyhow::Error),
    /// No answer within [`DISCONNECT_TIMEOUT`]. On BlueZ this means the daemon's
    /// record of the device is stale — it is still marked connected with no
    /// link behind it — and the call will never be answered. Trying again only
    /// waits as long again for the same silence, so a caller must not simply
    /// retry (and before 1.11.2 each such call also held one of the shared
    /// session's 128 D-Bus reply slots for good).
    Hung,
}

/// Classify a bounded disconnect: `None` = the timeout elapsed. Pure, so the
/// mapping is pinned by a test without a peripheral.
#[cfg(any(not(target_os = "linux"), test))]
fn classify_disconnect(res: Option<Result<()>>) -> DisconnectOutcome {
    match res {
        Some(Ok(())) => DisconnectOutcome::Done,
        Some(Err(e)) => DisconnectOutcome::Failed(e),
        None => DisconnectOutcome::Hung,
    }
}

/// Drop a connection, bounded by [`DISCONNECT_TIMEOUT`], reporting what happened.
///
/// On BlueZ the call goes out on a connection of its own ([`device_call`]), so
/// a disconnect left unanswered (a stale record) no longer costs the shared
/// session a reply slot; before 1.11.2 each stale-record episode cost two.
#[cfg(target_os = "linux")]
pub async fn disconnect_outcome(p: &Peripheral) -> DisconnectOutcome {
    let path = match device_call::object_path(&p.id().to_string()) {
        Ok(path) => path,
        Err(e) => return DisconnectOutcome::Failed(e.context("disconnect failed")),
    };
    disconnect_reply(device_call::call(path, "Disconnect", DISCONNECT_TIMEOUT).await)
}

/// What a disconnect's reply means. Pure.
#[cfg(target_os = "linux")]
fn disconnect_reply(reply: device_call::Reply) -> DisconnectOutcome {
    match reply {
        device_call::Reply::Done => DisconnectOutcome::Done,
        device_call::Reply::Refused(e) => DisconnectOutcome::Failed(e.context("disconnect failed")),
        device_call::Reply::NoAnswer => DisconnectOutcome::Hung,
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn disconnect_outcome(p: &Peripheral) -> DisconnectOutcome {
    let res = tokio::time::timeout(DISCONNECT_TIMEOUT, p.disconnect())
        .await
        .ok()
        .map(|r| r.context("disconnect failed"));
    classify_disconnect(res)
}

/// Cleanly drop a connection (best-effort), bounded by [`DISCONNECT_TIMEOUT`].
/// The tool commands use this; the light actor uses [`disconnect_outcome`] so
/// it can tell a hung disconnect from a failed one.
pub async fn disconnect(p: &Peripheral) -> Result<()> {
    match disconnect_outcome(p).await {
        DisconnectOutcome::Done => Ok(()),
        DisconnectOutcome::Failed(e) => Err(e),
        DisconnectOutcome::Hung => bail!(
            "disconnect not answered within {DISCONNECT_TIMEOUT:?} — the platform still \
             reports the device connected with no link behind it (stale device record)"
        ),
    }
}

/// Lower-case spaced hex for logging, e.g. `78 81 01 01 fb`.
pub fn hexstr(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The UUID statics `expect()` on a parse. They're compile-time constants,
    /// so a test is the right place to prove they're well-formed — otherwise a
    /// typo in `protocol::uuids` would only surface when a light is connected.
    #[test]
    fn gatt_uuids_parse_and_are_distinct() {
        assert_eq!(WRITE_UUID.to_string(), uuids::WRITE_CHAR);
        assert_eq!(NOTIFY_UUID.to_string(), uuids::NOTIFY_CHAR);
        assert_eq!(SERVICE_UUID.to_string(), uuids::SERVICE);
        assert_ne!(*WRITE_UUID, *NOTIFY_UUID);
        assert_ne!(*WRITE_UUID, *SERVICE_UUID);
    }

    #[test]
    fn addr_matching_compares_every_byte() {
        let target = [0xD6, 0x50, 0xF2, 0xF6, 0xBB, 0x1B];
        assert!(addr_matches(BDAddr::from(target), target));
        // A difference in ANY byte must fail — a near-miss MAC binding a light
        // to the wrong fixture is the one thing this must never do.
        for i in 0..6 {
            let mut other = target;
            other[i] ^= 0xFF;
            assert!(!addr_matches(BDAddr::from(other), target), "byte {i} ignored");
        }
        // Separator/case tolerance now lives entirely in `parse_mac` (the config
        // side); the platform hands us bytes. Pin that the two agree.
        for written in ["D6:50:F2:F6:BB:1B", "d6-50-f2-f6-bb-1b", "D650F2F6BB1B"] {
            assert!(addr_matches(BDAddr::from(target), parse_mac(written).unwrap()), "{written}");
        }
    }

    #[test]
    fn neewer_name_heuristic() {
        for n in ["NW-20240047&00000000", "NEEWER-TL21C", "nwr-something", "NH-PD20250030", "SL90 Pro"] {
            assert!(is_neewer_name(n), "{n} should match");
        }
        for n in ["LHB-B35DA7F3", "", "iPhone"] {
            assert!(!is_neewer_name(n), "{n} should not match");
        }
    }

    /// BlueZ maps `Transport = "auto"` to interleaved discovery on a dual-mode
    /// adapter, which runs a classic inquiry; only `"le"` keeps it out. A typo
    /// here is refused by BlueZ as an invalid argument, so it would show, but a
    /// value of "auto" would bring the inquiry back silently.
    #[cfg(target_os = "linux")]
    #[test]
    fn discovery_asks_bluez_for_le_devices_only() {
        let filter = discovery::le_filter();
        let transport = dbus::arg::cast::<String>(&*filter["Transport"].0);
        assert_eq!(transport.map(String::as_str), Some("le"));
        assert_eq!(dbus::arg::cast::<bool>(&*filter["DuplicateData"].0), Some(&true));
        assert_eq!(filter.len(), 2, "no other filter keys: {:?}", filter.keys().collect::<Vec<_>>());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_connection_level_failures_replace_the_discovery_connection() {
        for broken in [
            None,
            Some("org.freedesktop.DBus.Error.NoReply"),
            Some("org.freedesktop.DBus.Error.Timeout"),
            Some("org.freedesktop.DBus.Error.Disconnected"),
            Some("org.freedesktop.DBus.Error.LimitsExceeded"),
        ] {
            assert!(discovery::connection_unusable(broken), "{broken:?}");
        }
        // BlueZ's own answers keep it: replacing the connection would drop a
        // discovery BlueZ is running for it.
        for answer in [
            "org.bluez.Error.InProgress",
            "org.bluez.Error.NotReady",
            "org.bluez.Error.Failed",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.UnknownObject",
        ] {
            assert!(!discovery::connection_unusable(Some(answer)), "{answer}");
        }
    }

    #[test]
    fn hexstr_formats_frames_for_logs() {
        assert_eq!(hexstr(&[0x78, 0x81, 0x01, 0x01, 0xFB]), "78 81 01 01 fb");
        assert_eq!(hexstr(&[]), "");
    }

    #[test]
    fn adapter_id_is_the_first_token_of_the_info_string() {
        // What btleplug's BlueZ backend formats: "<id> (<modalias>)".
        assert_eq!(adapter_id_from_info("hci0 (usb:v1D6Bp0246d0552)"), "hci0");
        assert_eq!(adapter_id_from_info("hci1"), "hci1");
        assert_eq!(adapter_id_from_info("  hci2  (x)"), "hci2");
        assert_eq!(adapter_id_from_info(""), "");
    }

    #[tokio::test]
    async fn a_write_the_platform_never_completes_gives_up() {
        let limit = Duration::from_millis(20);
        // WinRT can leave a write pending for ever; it must fail, naming why.
        let hung = std::future::pending::<std::result::Result<(), std::io::Error>>();
        let e = write_bounded(hung, limit).await.expect_err("a hung write must fail");
        assert!(format!("{e:#}").contains("hung platform BLE call"), "{e:#}");
        // A completed write passes through unchanged, success and failure alike.
        assert!(write_bounded(async { Ok::<(), std::io::Error>(()) }, limit).await.is_ok());
        let refused = write_bounded(async { Err::<(), _>(std::io::Error::other("refused")) }, limit).await;
        assert!(format!("{:#}", refused.unwrap_err()).contains("refused"));
        // Shorter than the 30 s bluez-async allows a D-Bus call, so both
        // platforms give up at the same point.
        assert!(WRITE_TIMEOUT < Duration::from_secs(30));
    }

    #[test]
    fn disconnect_outcomes_are_classified_by_completion_not_success() {
        assert!(matches!(classify_disconnect(Some(Ok(()))), DisconnectOutcome::Done));
        assert!(matches!(classify_disconnect(Some(Err(anyhow::anyhow!("x")))), DisconnectOutcome::Failed(_)));
        // The timeout elapsing is the one outcome that must never be retried
        // blindly — it is the stale-record signature.
        assert!(matches!(classify_disconnect(None), DisconnectOutcome::Hung));
        // ...and the plain Result form reports it as an error that names the cause.
        let e = anyhow::anyhow!("d-bus");
        assert!(matches!(classify_disconnect(Some(Err(e))), DisconnectOutcome::Failed(_)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_device_call_targets_exactly_the_object_btleplug_uses() {
        // btleplug's id for a BlueZ device is its object path without
        // `/org/bluez/`, as `p.id().to_string()` gives it.
        assert_eq!(
            device_call::object_path("hci0/dev_FA_F8_A9_B9_41_1C").unwrap(),
            "/org/bluez/hci0/dev_FA_F8_A9_B9_41_1C"
        );
        assert_eq!(
            device_call::object_path("hci12/dev_d6_50_f2_f6_bb_1b").unwrap(),
            "/org/bluez/hci12/dev_d6_50_f2_f6_bb_1b"
        );
        for bad in [
            "",
            "hci0",
            "dev_FA_F8_A9_B9_41_1C",
            "hci0/",
            "hci0/dev_FA_F8_A9_B9_41",
            "hci0/dev_FA_F8_A9_B9_41_1C_00",
            "hci0/dev_FA:F8:A9:B9:41:1C",
            "hci0/service0010",
            "hci0/dev_FA_F8_A9_B9_41_1C/service0010",
            "hci0/../dev_FA_F8_A9_B9_41_1C",
            "hci 0/dev_FA_F8_A9_B9_41_1C",
            "FA:F8:A9:B9:41:1C",
        ] {
            assert!(device_call::object_path(bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_silence_counts_as_no_answer() {
        // libdbus reports its own timeout as NoReply; dbus-rs's async side as
        // Timeout ("Timeout waiting for reply").
        assert!(device_call::no_answer(Some("org.freedesktop.DBus.Error.NoReply")));
        assert!(device_call::no_answer(Some("org.freedesktop.DBus.Error.Timeout")));
        // Every answer that is an error is an answer: for a disconnect that is
        // "Failed", never the stale-record signature.
        for answer in [
            None,
            Some("org.bluez.Error.Failed"),
            Some("org.bluez.Error.NotConnected"),
            Some("org.bluez.Error.InProgress"),
            Some("org.freedesktop.DBus.Error.UnknownObject"),
            Some("org.freedesktop.DBus.Error.ServiceUnknown"),
            Some("org.freedesktop.DBus.Error.Disconnected"),
            Some("org.freedesktop.DBus.Error.LimitsExceeded"),
        ] {
            assert!(!device_call::no_answer(answer), "{answer:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_disconnect_reply_maps_as_the_bounded_call_did() {
        use device_call::Reply;
        assert!(matches!(disconnect_reply(Reply::Done), DisconnectOutcome::Done));
        assert!(matches!(disconnect_reply(Reply::NoAnswer), DisconnectOutcome::Hung));
        match disconnect_reply(Reply::Refused(anyhow::anyhow!("Not Connected"))) {
            DisconnectOutcome::Failed(e) => assert_eq!(format!("{e:#}"), "disconnect failed: Not Connected"),
            other => panic!("{other:?}"),
        }
        // A call that cannot be answered in time is given the same time as before.
        assert_eq!(DISCONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(CONNECT_CALL_TIMEOUT, Duration::from_secs(30));
        assert!(CONNECT_CALL_TIMEOUT < CONNECT_TIMEOUT);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_system_bus_path_comes_from_the_address() {
        use session_socket::bus_path;
        use std::path::PathBuf;
        assert_eq!(bus_path(None), Some(PathBuf::from("/var/run/dbus/system_bus_socket")));
        assert_eq!(
            bus_path(Some("unix:path=/run/dbus/system_bus_socket")),
            Some(PathBuf::from("/run/dbus/system_bus_socket"))
        );
        assert_eq!(
            bus_path(Some("unix:path=/run/dbus/system_bus_socket,guid=0123;tcp:host=x,port=1")),
            Some(PathBuf::from("/run/dbus/system_bus_socket"))
        );
        assert_eq!(bus_path(Some("unix:guid=1,path=/tmp/bus")), Some(PathBuf::from("/tmp/bus")));
        // Not a socket path: nothing to compare peers against.
        for other in ["unix:abstract=/tmp/dbus-x", "tcp:host=localhost,port=1", "", "path=/tmp/bus"] {
            assert_eq!(bus_path(Some(other)), None, "{other:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_is_known_by_its_proc_link_and_only_a_single_new_one_counts() {
        use session_socket::{new_one, socket_inode, Sock};
        use std::collections::HashSet;
        assert_eq!(socket_inode("socket:[123456]"), Some(123_456));
        for other in ["pipe:[123]", "anon_inode:[eventfd]", "/dev/null", "socket:[]", "socket:[12a]", "socket:123"] {
            assert_eq!(socket_inode(other), None, "{other:?}");
        }
        let s = |fd, inode| Sock { fd, inode };
        let before: HashSet<_> = [s(3, 10), s(9, 11)].into();
        assert_eq!(new_one(&before, &[s(3, 10), s(9, 11), s(12, 40)].into()), Some(s(12, 40)));
        // A descriptor number reused for a new connection is a new socket.
        assert_eq!(new_one(&before, &[s(3, 10), s(9, 99)].into()), Some(s(9, 99)));
        // None new, or two at once: cannot tell which is the session's.
        assert_eq!(new_one(&before, &before), None);
        assert_eq!(new_one(&before, &[s(3, 10), s(12, 40), s(13, 41)].into()), None);
        // One closing meanwhile does not hide the new one.
        assert_eq!(new_one(&before, &[s(12, 40)].into()), Some(s(12, 40)));
    }

    /// Against the real system bus where there is one (the VMs; a CI runner
    /// may have none, and then this proves nothing and says so): a session
    /// opened through [`BleStack`] is found, and replacing it makes the bus
    /// daemon drop its connection.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_replaced_session_leaves_the_bus() {
        let Ok(bus) = dbus::blocking::Connection::new_system() else {
            eprintln!("no system bus here; skipped");
            return;
        };
        let mine = || -> usize {
            let proxy = bus.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", Duration::from_secs(5));
            let (names,): (Vec<String>,) = proxy.method_call("org.freedesktop.DBus", "ListNames", ()).unwrap();
            names
                .iter()
                .filter(|n| n.starts_with(':'))
                .filter(|n| {
                    let pid: Result<(u32,), _> =
                        proxy.method_call("org.freedesktop.DBus", "GetConnectionUnixProcessID", (n.as_str(),));
                    pid.is_ok_and(|(pid,)| pid == std::process::id())
                })
                .count()
        };
        let before = mine();
        let mut stack = BleStack::new();
        // No adapter needed: listing them opens the session either way.
        let _ = stack.adapter_count().await;
        assert!(stack.socket.is_some(), "the new session's socket was not identified");
        assert_eq!(mine(), before + 1);
        stack.rebuild();
        // The daemon notices the shut socket at once; give it a moment.
        for _ in 0..50 {
            if mine() == before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(mine(), before, "the replaced session is still on the bus");
        // And a fresh one opens and is noted as before.
        let _ = stack.adapter_count().await;
        assert!(stack.socket.is_some());
        assert_eq!(mine(), before + 1);
        stack.rebuild();
    }

    #[test]
    fn bus_poisoning_is_recognised_anywhere_in_the_chain() {
        // The exact text dbus-daemon returns (bus/connection.c), as it reached
        // the log on 2026-09-02 wrapped in the listing context.
        let inner = anyhow::anyhow!("The maximum number of pending replies per connection has been reached");
        let wrapped = inner.context("listing peripherals");
        assert!(is_bus_poisoned(&wrapped));
        // The error NAME alone is enough too.
        assert!(is_bus_poisoned(&anyhow::anyhow!("org.freedesktop.DBus.Error.LimitsExceeded")));
        // Ordinary failures are not poisoning: an absent adapter or a dead
        // daemon self-heal and must not force a session rebuild.
        for other in [
            "listing peripherals: Unit dbus-org.bluez.service failed to load properly",
            "start_scan failed: Operation already in progress",
            "connect failed: le-connection-abort-by-local",
        ] {
            assert!(!is_bus_poisoned(&anyhow::anyhow!("{other}")), "{other}");
        }
    }

    #[test]
    fn a_missing_adapter_is_recognised_through_the_context_chain() {
        // `bridge::run` wraps a failed restart in context before it decides
        // whether to wait for an adapter, so the marker must survive that.
        let none = anyhow::Error::from(NoAdapter::None).context("bridge restart failed");
        assert!(is_no_adapter(&none));
        // Same message as before it had a type of its own.
        assert_eq!(NoAdapter::None.to_string(), "no Bluetooth adapter found — is Bluetooth enabled?");

        // A listing failure keeps its cause in the chain, printed exactly as the
        // old `.context("listing BLE adapters")` printed it — and a poisoned
        // session's refusal is still visible to `is_bus_poisoned` through it.
        let refused = btleplug::Error::Other(
            "The maximum number of pending replies per connection has been reached".into(),
        );
        let unlisted = anyhow::Error::from(NoAdapter::Unlisted(refused)).context("bridge restart failed");
        assert!(is_no_adapter(&unlisted));
        assert!(is_bus_poisoned(&unlisted));
        let shown = format!("{unlisted:#}");
        assert!(shown.starts_with("bridge restart failed: listing BLE adapters: "), "{shown}");

        // Anything else is not "no adapter" — it gets the ordinary backoff.
        for other in ["start_scan failed: Operation already in progress", "binding 0.0.0.0:6454"] {
            assert!(!is_no_adapter(&anyhow::anyhow!("{other}")), "{other}");
        }
    }

    #[test]
    fn presence_is_judged_by_id_and_never_guessed() {
        use AdapterPresence::*;
        let id = |s: &str| Some(s.to_string());
        // Listed: present, wherever it sits in the list.
        assert_eq!(presence_in("hci0", &[id("hci0")]), Present);
        assert_eq!(presence_in("hci0", &[id("hci1"), id("hci0")]), Present);
        // The 2026-10-14 incident: hci0 gone, the same dongle back as hci1.
        assert_eq!(presence_in("hci0", &[id("hci1")]), Gone);
        // No adapter at all (unplugged, or mid re-enumeration).
        assert_eq!(presence_in("hci0", &[]), Gone);
        // An adapter that could not be identified might be ours: never Gone.
        assert!(matches!(presence_in("hci0", &[None]), Unknown(_)));
        assert!(matches!(presence_in("hci0", &[id("hci1"), None]), Unknown(_)));
        // ...but a positive match still wins over an unidentifiable neighbour.
        assert_eq!(presence_in("hci0", &[None, id("hci0")]), Present);
        // Prefix-equal ids are different adapters.
        assert_eq!(presence_in("hci1", &[id("hci10")]), Gone);
    }

    #[test]
    fn gone_tracker_confirms_only_an_unbroken_absence() {
        use AdapterPresence::*;
        use GoneEdge::*;
        let limit = ADAPTER_GONE_AFTER;
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let unknown = Unknown("daemon down".into());

        // Present throughout: nothing happens.
        let mut g = GoneTracker::default();
        assert_eq!(g.observe(&Present, at(0), limit), Steady);
        assert_eq!(g.observe(&Present, at(5), limit), Steady);

        // Gone: announced once, quiet while short of the limit, confirmed at it
        // (inclusive) and on every observation after, until it returns.
        assert_eq!(g.observe(&Gone, at(10), limit), Vanished);
        assert_eq!(g.observe(&Gone, at(15), limit), Steady);
        assert_eq!(g.observe(&Gone, at(24), limit), Steady);
        assert_eq!(g.observe(&Gone, at(25), limit), Confirmed { gone_for: limit });
        assert_eq!(g.observe(&Gone, at(30), limit), Confirmed { gone_for: Duration::from_secs(20) });

        // A bluetoothd restart: gone for a moment, then listed again — the
        // return ends the run, so a later absence starts counting afresh.
        let mut g = GoneTracker::default();
        assert_eq!(g.observe(&Gone, at(0), limit), Vanished);
        assert_eq!(g.observe(&Present, at(5), limit), Returned { after: Duration::from_secs(5) });
        assert_eq!(g.observe(&Gone, at(14), limit), Vanished);
        assert_eq!(g.observe(&Gone, at(20), limit), Steady, "the earlier absence must not count");

        // Unknown neither starts a run nor ends one: a daemon that is down
        // proves nothing about the adapter either way.
        let mut g = GoneTracker::default();
        assert_eq!(g.observe(&unknown, at(0), limit), Steady);
        assert_eq!(g.observe(&unknown, at(60), limit), Steady, "Unknown alone must never confirm");
        assert_eq!(g.observe(&Gone, at(61), limit), Vanished);
        assert_eq!(g.observe(&unknown, at(70), limit), Steady);
        assert_eq!(g.observe(&Gone, at(76), limit), Confirmed { gone_for: limit });

        // A clock that appears to run backwards saturates instead of panicking.
        let mut g = GoneTracker::default();
        assert_eq!(g.observe(&Gone, at(10), limit), Vanished);
        assert_eq!(g.observe(&Gone, at(0), limit), Steady);
        assert_eq!(g.observe(&Present, at(0), limit), Returned { after: Duration::ZERO });
    }

    #[test]
    fn stack_verdict_needs_a_long_unbroken_failure_run() {
        use StackVerdict::*;
        let dead = STACK_DEAD_AFTER;
        let ms = |d: Duration| d.as_millis() as u64;
        // Nothing observed yet, or a success with no failure since: healthy.
        assert_eq!(verdict(0, UNSET, UNSET, false, dead), Healthy);
        assert_eq!(verdict(10_000, 9_000, UNSET, false, dead), Healthy);
        // A failure run shorter than the limit is healthy (transient adapter loss).
        assert_eq!(verdict(60_000, 1_000, 5_000, false, dead), Healthy);
        // Exactly the limit, with the last success outside the window: dead.
        let t = 5_000 + ms(dead);
        assert_eq!(verdict(t, 1_000, 5_000, false, dead), Dead { failing_for: dead });
        // ...and dead with no success EVER (a bridge that started poisoned).
        assert_eq!(verdict(t, UNSET, 5_000, false, dead), Dead { failing_for: dead });
        // A success inside the window (racing writer) keeps it alive.
        assert_eq!(verdict(t, t - 1_000, 5_000, false, dead), Healthy);
        // The poisoned flag wins outright, streak or not.
        assert_eq!(verdict(0, UNSET, UNSET, true, dead), Poisoned);
        assert_eq!(verdict(t, t, UNSET, true, dead), Poisoned);
        // A clock that appears to run backwards saturates rather than panicking.
        assert_eq!(verdict(0, UNSET, 5_000, false, dead), Healthy);
    }
}
