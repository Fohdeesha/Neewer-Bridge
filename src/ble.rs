//! The BLE layer, on btleplug: finding adapters and lights, connecting, reading
//! and writing. The per-light logic (`light.rs`) is built on these.
//!
//! Every call the platform might never answer has a time limit here. On Linux
//! the ones BlueZ is known to leave unanswered go out on a D-Bus connection of
//! their own: each unanswered call keeps one of its connection's 128 reply
//! slots until that connection closes, and on btleplug's shared session that
//! ends with the bus refusing everything.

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
/// The address is part of the listing, so this costs nothing. A peripheral's
/// properties are a D-Bus round trip each on BlueZ, so the lookups below, which
/// poll over every device in range, ask only the one that matches here.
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

/// The Neewer GATT UUIDs, parsed once.
static WRITE_UUID: LazyLock<Uuid> =
    LazyLock::new(|| Uuid::parse_str(uuids::WRITE_CHAR).expect("valid write char uuid"));
static NOTIFY_UUID: LazyLock<Uuid> =
    LazyLock::new(|| Uuid::parse_str(uuids::NOTIFY_CHAR).expect("valid notify char uuid"));
static SERVICE_UUID: LazyLock<Uuid> =
    LazyLock::new(|| Uuid::parse_str(uuids::SERVICE).expect("valid service uuid"));

/// Acquire a BLE adapter by its `[ble] adapter` selector (see [`choose`]), on a
/// session of its own. For the tool commands; the bridge holds a [`BleStack`].
pub async fn acquire_adapter(selector: &str) -> Result<Adapter> {
    BleStack::new().adapter(selector).await
}

/// The bridge's handle on the platform BLE session.
///
/// On BlueZ a session is a D-Bus connection that btleplug never closes, even
/// after the session is dropped, and the system bus allows a user 256 of them.
/// So on Linux the session's own socket is noted when it opens, and shut when
/// the session is replaced ([`BleStack::rebuild`]): the bus then drops the
/// connection, and any replies still owed on it.
pub struct BleStack {
    manager: Option<Manager>,
    socket: Option<SessionSocket>,
    /// The adapter in use, as (selector, address). It may come back under
    /// another name: a USB dongle the kernel resets does.
    chosen: Option<(String, [u8; 6])>,
}

impl BleStack {
    pub fn new() -> Self {
        Self { manager: None, socket: None, chosen: None }
    }

    /// Open the session if there is none.
    async fn ensure(&mut self) -> Result<Manager> {
        if self.manager.is_none() {
            let (manager, socket) = open_session().await?;
            self.manager = Some(manager);
            self.socket = socket;
        }
        Ok(self.manager.clone().expect("just created"))
    }

    /// The adapter `selector` names (see [`choose`]), on this session, opened if
    /// needed. An adapter this process already chose for the same selector is
    /// recognised by its address and kept, whatever it is called now.
    pub async fn adapter(&mut self, selector: &str) -> Result<Adapter> {
        let manager = self.ensure().await?;
        let mut listed = list(&manager).await?;
        let known = self.chosen.as_ref().filter(|(s, _)| s == selector).map(|(_, address)| *address);
        let pick = known
            .and_then(|address| listed.iter().position(|l| l.address == Some(address)))
            .or_else(|| choose(selector, &listed));
        let Some(index) = pick else {
            let present: Vec<String> = listed.iter().map(ListedAdapter::describe).collect();
            return Err(NoAdapter::Unmatched { selector: selector.into(), present }.into());
        };
        info!(index, adapter = %listed[index].describe(), of = listed.len(), "using BLE adapter");
        let ListedAdapter { adapter, address, .. } = listed.swap_remove(index);
        if let Some(address) = address {
            self.chosen = Some((selector.into(), address));
        }
        Ok(adapter)
    }

    /// Whether [`BleStack::adapter`] would find one now.
    pub async fn has_adapter(&mut self, selector: &str) -> Result<bool> {
        let manager = self.ensure().await?;
        let listed = match list(&manager).await {
            Ok(listed) => listed,
            Err(NoAdapter::Unlisted(e)) => return Err(NoAdapter::Unlisted(e).into()),
            Err(_) => return Ok(false),
        };
        let known = self.chosen.as_ref().filter(|(s, _)| s == selector).map(|(_, address)| *address);
        Ok(known.is_some_and(|a| listed.iter().any(|l| l.address == Some(a))) || choose(selector, &listed).is_some())
    }

    /// Discard the session, so the next use opens a new one, and close its bus
    /// connection where it is known (Linux).
    pub fn rebuild(&mut self) {
        self.manager = None;
        if let Some(socket) = self.socket.take() {
            close_session(socket);
        }
    }

    /// The session, once opened: a clone, which shares it.
    pub fn manager(&self) -> Option<Manager> {
        self.manager.clone()
    }
}

#[cfg(target_os = "linux")]
type SessionSocket = session_socket::Sock;
/// Nothing to note: only BlueZ's sessions are bus connections.
#[cfg(not(target_os = "linux"))]
#[allow(dead_code)] // never made: there is nothing to note
struct SessionSocket;

/// Open a platform session, noting which bus socket it uses (Linux): the one
/// socket to the system bus that appeared while it opened. If that is not
/// exactly one, it stays unknown, and is not closed when the session is
/// replaced.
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

/// No Bluetooth adapter can be used right now. A type of its own so the bridge
/// can tell "wait for one to appear" from a crash (see [`is_no_adapter`]).
#[derive(Debug)]
pub enum NoAdapter {
    /// The platform lists no adapter.
    None,
    /// The configured one is not among those listed.
    Unmatched { selector: String, present: Vec<String> },
    /// The adapter list could not be read (on Linux, bluetoothd not running).
    Unlisted(btleplug::Error),
}

impl std::fmt::Display for NoAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoAdapter::None => f.write_str("no Bluetooth adapter found — is Bluetooth enabled?"),
            NoAdapter::Unmatched { selector, present } => write!(
                f,
                "no Bluetooth adapter matches `adapter = \"{selector}\"`; present: {}",
                present.join(", ")
            ),
            NoAdapter::Unlisted(_) => f.write_str("listing BLE adapters"),
        }
    }
}

impl std::error::Error for NoAdapter {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            NoAdapter::None | NoAdapter::Unmatched { .. } => None,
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

/// One adapter the platform lists.
struct ListedAdapter<A = Adapter> {
    adapter: A,
    /// The platform's text for it, `hci0 (usb:v1D6Bp0246d0552)` on BlueZ.
    info: String,
    /// Its Bluetooth address, where the platform tells (Linux).
    address: Option<[u8; 6]>,
}

impl<A> ListedAdapter<A> {
    fn describe(&self) -> String {
        match self.address {
            Some(address) => format!("{} {}", self.info, crate::config::format_mac(address)),
            None => self.info.clone(),
        }
    }
}

/// Every adapter, in a fixed order: by number (`hci0`, `hci1`, `hci10`). The
/// platform library lists them in random order on Linux.
async fn list(manager: &Manager) -> std::result::Result<Vec<ListedAdapter>, NoAdapter> {
    let adapters = manager.adapters().await.map_err(NoAdapter::Unlisted)?;
    let mut listed = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        let info = adapter.adapter_info().await.unwrap_or_else(|_| "<unknown>".into());
        let index = crate::hci::hci_index(&adapter_id_from_info(&info));
        let address = index.and_then(crate::hci::adapter_address);
        listed.push(ListedAdapter { adapter, info, address });
    }
    if listed.is_empty() {
        return Err(NoAdapter::None);
    }
    in_order(&mut listed);
    Ok(listed)
}

fn in_order<A>(listed: &mut [ListedAdapter<A>]) {
    listed.sort_by_cached_key(|l| {
        let id = adapter_id_from_info(&l.info);
        (crate::hci::hci_index(&id).unwrap_or(u16::MAX), id)
    });
}

/// Which adapter `[ble] adapter` means. Pure.
///
/// - `default`: the first,
/// - a number: that position in the list (see the `adapters` command),
/// - an address (`00:1A:7D:DA:71:13`): that very adapter, the only name that
///   cannot change (Linux),
/// - anything else: its id (`hci1`), or failing that, part of its text.
///
/// `None` if nothing matches. Never a guess: with a built-in radio and a dongle
/// a wrong one looks like broken lights.
fn choose<A>(selector: &str, listed: &[ListedAdapter<A>]) -> Option<usize> {
    let selector = selector.trim();
    if selector.eq_ignore_ascii_case("default") {
        return (!listed.is_empty()).then_some(0);
    }
    if selector.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '-') {
        if let Ok(address) = parse_mac(selector) {
            return listed.iter().position(|l| l.address == Some(address));
        }
    }
    if let Ok(index) = selector.parse::<usize>() {
        return (index < listed.len()).then_some(index);
    }
    let wanted = selector.to_lowercase();
    let by_id = listed.iter().position(|l| adapter_id_from_info(&l.info).eq_ignore_ascii_case(&wanted));
    // Part of `hci10` is no `hci1`.
    if by_id.is_some() || crate::hci::hci_index(&wanted).is_some() {
        return by_id;
    }
    listed.iter().position(|l| l.info.to_lowercase().contains(&wanted))
}

/// The platform's own id for an adapter (`hci0` on BlueZ), out of its info text
/// (`hci0 (usb:v1D6Bp0246d0552)`).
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
// Adapter presence: is the adapter the bridge is using still there at all?
//
// A USB dongle the kernel resets can come back under another name. The old
// handle does not show it: the listing each missing light polls still succeeds,
// it is just empty. So the platform is asked whether it still lists the adapter.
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
// Stack health: is the platform BLE session usable at all?
//
// The bus can come to refuse every call on the session's connection, for good.
// A light's own retries cannot tell: each sees only its own failure. So the
// calls every light shares report how they went here, and the bridge's watchdog
// replaces the session when nothing has worked for a long time, or at once when
// the bus says why.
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

/// The adapters with their position and text, for the `adapters` command and so
/// users know what to put in `[ble] adapter`.
pub async fn list_adapters() -> Result<Vec<(usize, String)>> {
    let manager = Manager::new().await.context("creating BLE manager")?;
    match list(&manager).await {
        Ok(listed) => Ok(listed.iter().map(ListedAdapter::describe).enumerate().collect()),
        Err(NoAdapter::None) => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Scan for `secs` seconds and return everything seen (Neewer or not). Sorted by
/// descending RSSI (strongest first).
pub async fn scan(adapter: &Adapter, secs: u64) -> Result<Vec<Found>> {
    info!(seconds = secs, "starting BLE scan");
    discovery::start(adapter)
        .await
        .context("start_scan failed (check Bluetooth permissions / adapter power)")?;
    tokio::time::sleep(Duration::from_secs(secs)).await;
    // The scan is stopped before an error of the listing is passed on.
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
        let peripherals = match adapter.peripherals().await.context("listing peripherals") {
            Ok(list) => list,
            Err(e) => {
                let _ = discovery::stop(adapter).await;
                return Err(e);
            }
        };
        for p in peripherals {
            if !addr_matches(p.address(), target_bytes) {
                continue;
            }
            // Before the scan is stopped: BlueZ drops what it found some time
            // after that.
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

/// Start a discovery scan. In the bridge only the coordinator does
/// ([`crate::scan`]), in bursts and only while a light needs it: a scan
/// competes with the connections for the radio, and a permanent one chokes a
/// cheap USB controller.
pub async fn start_scan(adapter: &Adapter) -> Result<()> {
    let started = discovery::start(adapter)
        .await
        .context("start_scan failed (check Bluetooth permissions / adapter power)");
    if started.is_ok() {
        DISCOVERY_STARTS.fetch_add(1, Ordering::Relaxed);
    }
    observed(started)
}

/// Stop the scan [`start_scan`] started.
pub async fn stop_scan(adapter: &Adapter) -> Result<()> {
    observed(discovery::stop(adapter).await.context("stop_scan failed"))
}

/// How long ending the scan may hold up a shutdown.
const END_SCAN_TIMEOUT: Duration = Duration::from_secs(2);

/// End any scan this process started, when the bridge stops or restarts: a
/// burst that was cut off would otherwise run on until the next one.
pub async fn end_scan(adapter: &Adapter) {
    if tokio::time::timeout(END_SCAN_TIMEOUT, discovery::stop(adapter)).await.is_err() {
        debug!("the platform did not stop the discovery scan in time");
        drop(discovery::hang_up());
    }
}

/// Starting and stopping discovery.
///
/// btleplug asks BlueZ for `Transport = auto`, which on a dual-mode adapter
/// also runs a classic Bluetooth inquiry. The lights are LE only, so it finds
/// nothing, and an inquiry the controller refuses to cancel leaves the
/// kernel's discovery stuck: no light that drops can reconnect after that. So
/// on Linux discovery is started here, with `Transport = le`.
///
/// BlueZ ties a discovery to the D-Bus connection that asked for it, so one is
/// kept for this, and replaced only when it stops working. What is found shows
/// up in btleplug's listing as usual.
#[cfg(target_os = "linux")]
mod discovery {
    use std::sync::Mutex;
    use std::time::Duration;

    use anyhow::{anyhow, Context, Result};
    use btleplug::platform::Adapter;
    use dbus::arg::{PropMap, Variant};
    use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
    use dbus::blocking::{Connection, Proxy};

    /// Each call normally answers within milliseconds.
    const CALL_TIMEOUT: Duration = Duration::from_secs(10);
    const ADAPTER: &str = "org.bluez.Adapter1";

    static CONNECTION: Mutex<Option<Connection>> = Mutex::new(None);

    /// The filter every scan uses: LE devices only, every advertisement
    /// reported.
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
            // BlueZ refuses to start discovery on an adapter that is off.
            proxy.set(ADAPTER, "Powered", true)?;
            proxy.method_call::<(), _, _, _>(ADAPTER, "SetDiscoveryFilter", (le_filter(),))?;
            proxy.method_call::<(), _, _, _>(ADAPTER, "StartDiscovery", ())
        })
        .await
    }

    pub async fn stop(adapter: &Adapter) -> Result<()> {
        let stopped = on_adapter(adapter, |proxy| proxy.method_call::<(), _, _, _>(ADAPTER, "StopDiscovery", ())).await;
        if stopped.is_err() {
            // Before anybody starts a scan on the next one.
            let _ = hang_up().await;
        }
        stopped
    }

    /// Close the connection. BlueZ ends a discovery when the client that asked
    /// for it leaves the bus, so this works when nothing else does; a scan left
    /// running would go on for as long as the bridge does. It is done when the
    /// call still out on it, if there is one, has ended.
    pub fn hang_up() -> tokio::task::JoinHandle<()> {
        tokio::task::spawn_blocking(|| {
            CONNECTION.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        })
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

    /// Nothing to close.
    pub fn hang_up() -> tokio::task::JoinHandle<()> {
        tokio::spawn(async {})
    }
}

/// Look for a peripheral with `target_mac` among those already discovered by the
/// coordinated scan. Returns `(peripheral, ble_name, rssi)` or `None` if not
/// seen yet.
///
/// The RSSI is read here because it is that of the light's advertising: BlueZ
/// clears it once the light connects.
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
        // Unreadable properties do not make it another light: the caller can do
        // without a name, and the RSSI is only for the log.
        let (name, rssi) = match p.properties().await {
            Ok(Some(props)) => (props.local_name.unwrap_or_default(), props.rssi),
            _ => (String::new(), None),
        };
        return Ok(Some((p, name, rssi)));
    }
    Ok(None)
}

/// What to call an adapter on the web page: its id, and who made it if it is a
/// USB one that says so (`hci0 Realtek`). BlueZ's own name for it is the
/// machine's host name, which tells nobody anything.
pub fn adapter_name(id: &str) -> String {
    let maker = adapter_object_name(id)
        .and_then(|id| std::fs::read_to_string(format!("/sys/class/bluetooth/{id}/device/../manufacturer")).ok());
    match maker.as_deref().map(str::trim) {
        Some(maker) if !maker.is_empty() => format!("{id} {maker}"),
        _ => id.to_string(),
    }
}

/// `id` if it is a plain adapter name such as `hci0`, safe to put in a path.
fn adapter_object_name(id: &str) -> Option<&str> {
    crate::recovery::adapter_object_path(id).is_ok().then_some(id)
}

/// Every Neewer light a scan has turned up and that is in range now, as
/// `(MAC, advertised name, signal)`. For the web page's list of new lights.
///
/// `others` remembers the devices that turned out to be something else, so each
/// is asked for its name once and not every time ([`find_scanned`] has the
/// reason that matters).
pub async fn neewer_in_range(
    adapter: &Adapter,
    others: &mut std::collections::HashSet<String>,
) -> Result<Vec<(String, String, Option<i16>)>> {
    // Phones and the like change their address all day long.
    if others.len() > 2000 {
        others.clear();
    }
    let mut found = Vec::new();
    for p in observed(adapter.peripherals().await.context("listing peripherals"))? {
        let mac = normalize_mac(&p.address().to_string());
        if others.contains(&mac) {
            continue;
        }
        let Ok(Some(props)) = p.properties().await else { continue };
        let name = props.local_name.unwrap_or_default();
        if !props.services.contains(&SERVICE_UUID) && !is_neewer_name(&name) {
            if !name.is_empty() {
                others.insert(mac);
            }
            continue;
        }
        // BlueZ keeps records of devices that are long gone, but gives a signal
        // only for one the current scan has heard.
        if cfg!(target_os = "linux") && props.rssi.is_none() {
            continue;
        }
        found.push((mac, name, props.rssi));
    }
    Ok(found)
}

/// Find any readable characteristic for use as a non-mutating liveness probe
/// (the connection check in `light.rs`). On Windows that is usually Generic
/// Access's Device Name. On BlueZ, which keeps that one to itself, the lights
/// known so far have none.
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

/// What the platform says about a light's connection.
#[derive(Debug)]
pub enum LinkState {
    Up,
    /// Not connected, or the platform no longer knows the light at all.
    Down,
    /// It gave no answer.
    Unknown(anyhow::Error),
}

pub async fn link_state(p: &Peripheral) -> LinkState {
    match p.is_connected().await.context("reading the connection state") {
        Ok(up) => {
            note_ok();
            if up { LinkState::Up } else { LinkState::Down }
        }
        Err(e) if is_silence(&e) => {
            // A light parked on a stale record asks nothing else, so this may
            // be all there is to tell that the session is dead.
            note_error(&e);
            LinkState::Unknown(e)
        }
        Err(_) => LinkState::Down,
    }
}

/// [`link_state`] for callers that only want to know whether it is up.
pub async fn is_connected(p: &Peripheral) -> bool {
    matches!(link_state(p).await, LinkState::Up)
}

/// Whether an error means the platform never answered, rather than answered
/// with an error (as BlueZ does for a light whose record it has deleted). Pure.
pub fn is_silence(e: &anyhow::Error) -> bool {
    /// What the D-Bus libraries say when no answer comes, or the bus is gone.
    const TEXTS: [&str; 6] = [
        "Timeout waiting for reply",
        "Did not receive a reply",
        "Error.NoReply",
        "Error.Timeout",
        "disconnected from D-Bus",
        "Failed to send message",
    ];
    is_bus_poisoned(e) || e.chain().any(|cause| TEXTS.iter().any(|text| cause.to_string().contains(text)))
}

/// The characteristics needed to talk to a Neewer light.
pub struct NeewerChars {
    pub write: Characteristic,
    pub notify: Option<Characteristic>,
}

/// How long a light gets to answer a connect. Weak ones have taken 21 s.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connected light gets to list its services. The platform library
/// allows 5 s on Linux and then hangs up on a link that works.
pub const DISCOVER_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a light could not be connected.
#[derive(Debug)]
pub struct ConnectError {
    /// What went wrong, without anything that varies from one attempt to the
    /// next, so repeats can be recognised.
    pub what: String,
    /// How long the link was up, if it came up at all.
    pub up_for: Option<Duration>,
    /// Whether the light was reached: then the adapter works, and resetting it
    /// would not help. That a link came up does not say so. A controller
    /// reports one as soon as it has asked for it, and takes it back in well
    /// under a second if nobody answers; and one that carries nothing stays up
    /// until we give up on it.
    pub reached: bool,
}

impl ConnectError {
    fn new(what: impl Into<String>) -> Self {
        Self { what: what.into(), up_for: None, reached: false }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.what)?;
        match self.up_for {
            Some(t) => write!(f, " (the link was up for {:.1} s)", t.as_secs_f32()),
            None => Ok(()),
        }
    }
}

impl std::error::Error for ConnectError {}

/// A link that lasts this long is one the light has answered on.
#[cfg(any(target_os = "linux", test))]
const LINK_CONFIRMED: Duration = Duration::from_secs(1);

/// How an attempt to bring a link up went, step by step. Pure: fed what BlueZ
/// says, in order, it decides when the attempt is over. Everything BlueZ may
/// leave out has a way to end it: a `Connect` that is never answered, one that
/// is answered with success although there is no link (BlueZ does that when the
/// kernel drops the attempt), a link that comes up and drops, and a light whose
/// record BlueZ deletes meanwhile, after which no answer can come.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
struct Attempt {
    started: Instant,
    up_at: Option<Instant>,
    /// `Connect` was answered with success. Only `Connected` makes that a link.
    answered: bool,
    resolved: bool,
}

/// Something BlueZ said during an [`Attempt`].
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Said {
    /// The answer to `Connect`.
    Answered(std::result::Result<(), String>),
    Connected(bool),
    ServicesResolved(bool),
    /// Its record of the light is gone.
    Forgotten,
}

#[cfg(any(target_os = "linux", test))]
impl Attempt {
    fn new(now: Instant) -> Self {
        Self { started: now, up_at: None, answered: false, resolved: false }
    }

    /// When to give up if nothing more is said.
    fn deadline(&self) -> Instant {
        match self.up_at {
            Some(up) => up + DISCOVER_TIMEOUT,
            None => self.started + CONNECT_TIMEOUT,
        }
    }

    /// `Some` once the attempt is over.
    fn hear(&mut self, said: Said, now: Instant) -> Option<std::result::Result<(), ConnectError>> {
        let refused = match said {
            Said::Connected(true) => {
                self.up_at.get_or_insert(now);
                None
            }
            Said::Answered(Ok(())) => {
                self.answered = true;
                None
            }
            Said::ServicesResolved(resolved) => {
                self.resolved = resolved;
                None
            }
            Said::Connected(false) if self.up_at.is_some() => Some(String::new()),
            Said::Connected(false) => self.answered.then(|| "BlueZ reported success without a link".into()),
            Said::Answered(Err(words)) => Some(words),
            Said::Forgotten => Some("BlueZ deleted its record of the light while connecting".into()),
        };
        match (self.up_at, refused) {
            (Some(_), None) if self.resolved => Some(Ok(())),
            (_, None) => None,
            (None, Some(words)) => Some(Err(ConnectError::new(format!("connect failed: {words}")))),
            (Some(up), Some(_)) => {
                let up_for = now.saturating_duration_since(up);
                let what = "the link came up and dropped again".into();
                Some(Err(ConnectError { what, up_for: Some(up_for), reached: up_for >= LINK_CONFIRMED }))
            }
        }
    }

    /// The attempt ran out of time.
    fn timed_out(&self, now: Instant) -> ConnectError {
        match self.up_at {
            Some(up) => ConnectError {
                what: format!("the light did not list its services within {} s", DISCOVER_TIMEOUT.as_secs()),
                up_for: Some(now.saturating_duration_since(up)),
                reached: false,
            },
            None => ConnectError::new(format!(
                "connect failed: no answer from bluetoothd within {} s",
                CONNECT_TIMEOUT.as_secs()
            )),
        }
    }
}

/// Bring the link up and wait until the light's services are known.
#[cfg(target_os = "linux")]
async fn link_up(p: &Peripheral) -> std::result::Result<(), ConnectError> {
    let path = device_call::object_path(&p.id().to_string()).map_err(|e| ConnectError::new(format!("{e:#}")))?;
    tokio::task::spawn_blocking(move || device_call::link_up(&path))
        .await
        .unwrap_or_else(|e| Err(ConnectError::new(format!("connect task: {e}"))))
}

#[cfg(not(target_os = "linux"))]
async fn link_up(p: &Peripheral) -> std::result::Result<(), ConnectError> {
    match tokio::time::timeout(CONNECT_TIMEOUT + Duration::from_secs(15), p.connect()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(ConnectError::new(format!("connect failed: {e:#}"))),
        Err(_) => Err(ConnectError::new("connect failed: the platform gave no answer")),
    }
}

/// `Device1` calls that bluetoothd may never answer, each on a D-Bus connection
/// of its own that is closed after it (see the module docs).
#[cfg(target_os = "linux")]
mod device_call {
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, bail, Result};
    use dbus::arg::{PropMap, RefArg};
    use dbus::blocking::Connection;
    use dbus::channel::{BusType, Channel};
    use dbus::message::MessageType;
    use dbus::Message;

    use super::{Attempt, ConnectError, Said};

    const DEVICE: &str = "org.bluez.Device1";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    /// After this long with nothing said, ask how things stand: a bluetoothd
    /// that was restarted meanwhile has nothing to announce.
    const ASK_AGAIN: Duration = Duration::from_secs(5);

    /// How a call ended.
    #[derive(Debug)]
    pub enum Reply {
        Done,
        /// BlueZ answered with an error, or the call could not be made.
        Refused(anyhow::Error),
        /// No answer in the time allowed.
        NoAnswer,
    }

    /// [`super::link_up`], blocking: `Connect` on the device at `path`, then
    /// whatever BlueZ says about it until the attempt is over.
    pub fn link_up(path: &str) -> std::result::Result<(), ConnectError> {
        let failed = |e: String| ConnectError::new(format!("connect failed: {e}"));
        let bus = Channel::get_private(BusType::System).map_err(|e| failed(format!("connecting to the system D-Bus: {e}")))?;
        for rule in [
            format!("type='signal',sender='org.bluez',interface='{PROPERTIES}',member='PropertiesChanged',path='{path}'"),
            "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesRemoved'".into(),
        ] {
            let add = Message::new_method_call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "AddMatch")
                .map_err(failed)?
                .append1(rule);
            bus.send_with_reply_and_block(add, Duration::from_secs(10)).map_err(|e| failed(e.to_string()))?;
        }
        let call = |iface: &str, method: &str| Message::new_method_call("org.bluez", path, iface, method).map_err(failed);
        let send = |msg: Message| bus.send(msg).map_err(|()| failed("the D-Bus connection closed".into()));
        let mut attempt = Attempt::new(Instant::now());
        let connect = send(call(DEVICE, "Connect")?)?;
        // BlueZ announces only changes, so ask: now, for where things stand
        // already, and again whenever that may have been missed.
        let ask = || send(call(PROPERTIES, "GetAll")?.append1(DEVICE));
        let mut state = ask()?;
        loop {
            let now = Instant::now();
            let left = attempt.deadline().saturating_duration_since(now);
            if left.is_zero() {
                return Err(attempt.timed_out(now));
            }
            let Some(msg) = bus.blocking_pop_message(left.min(ASK_AGAIN)).map_err(|e| failed(e.to_string()))? else {
                state = ask()?;
                continue;
            };
            for said in heard(msg, path, connect, state) {
                if said == Said::Answered(Ok(())) {
                    state = ask()?;
                }
                if let Some(over) = attempt.hear(said, Instant::now()) {
                    return over;
                }
            }
        }
    }

    /// What one message says about the device at `path`; `connect` and `state`
    /// are the serials of the `Connect` and of the last question about it.
    pub(super) fn heard(mut msg: Message, path: &str, connect: u32, state: u32) -> Vec<Said> {
        match msg.msg_type() {
            MessageType::MethodReturn | MessageType::Error if msg.get_reply_serial() == Some(connect) => {
                vec![Said::Answered(msg.as_result().map(|_| ()).map_err(|e| words(&e)))]
            }
            // Nobody knows the device any more.
            MessageType::Error if msg.get_reply_serial() == Some(state) => vec![Said::Forgotten],
            MessageType::MethodReturn if msg.get_reply_serial() == Some(state) => {
                msg.read1::<PropMap>().map(|props| changes(&props)).unwrap_or_default()
            }
            MessageType::Signal if msg.member().is_some_and(|m| &*m == "PropertiesChanged") => {
                if msg.path().is_none_or(|p| &*p != path) {
                    return Vec::new();
                }
                match msg.read2::<&str, PropMap>() {
                    Ok((DEVICE, props)) => changes(&props),
                    _ => Vec::new(),
                }
            }
            MessageType::Signal if msg.member().is_some_and(|m| &*m == "InterfacesRemoved") => {
                match msg.read2::<dbus::Path, Vec<&str>>() {
                    Ok((gone, ifaces)) if &*gone == path && ifaces.contains(&DEVICE) => vec![Said::Forgotten],
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    /// The two properties an attempt is judged by, the link first.
    fn changes(props: &PropMap) -> Vec<Said> {
        let flag = |name: &str| props.get(name).and_then(|v| v.0.as_i64()).map(|v| v != 0);
        let connected = flag("Connected").map(Said::Connected);
        connected.into_iter().chain(flag("ServicesResolved").map(Said::ServicesResolved)).collect()
    }

    /// BlueZ's own words for an error (`le-connection-abort-by-local`).
    fn words(e: &dbus::Error) -> String {
        e.message().or(e.name()).unwrap_or("D-Bus call failed").to_string()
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
            match proxy.method_call::<(), _, _, _>(DEVICE, method, ()) {
                Ok(()) => Reply::Done,
                Err(e) if no_answer(e.name()) => Reply::NoAnswer,
                Err(e) => Reply::Refused(anyhow!("{}", words(&e))),
            }
            // `conn` closes here, and the bus forgets any reply still owed on it.
        })
        .await;
        joined.unwrap_or_else(|e| Reply::Refused(anyhow!("D-Bus call task: {e}")))
    }
}

/// Connect, wait for the light's services and read them.
async fn connect_and_discover(p: &Peripheral) -> std::result::Result<(), ConnectError> {
    link_up(p).await?;
    // A completed connect proves the session works. A failed one proves nothing
    // about it: that is usually the light.
    note_ok();
    let up_at = Instant::now();
    let failed = |what: String| ConnectError { what, up_for: Some(up_at.elapsed()), reached: true };
    match tokio::time::timeout(DISCOVER_TIMEOUT, p.discover_services()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(failed(format!("reading the light's services failed: {e:#}"))),
        Err(_) => Err(failed(format!("reading the light's services took over {} s", DISCOVER_TIMEOUT.as_secs()))),
    }
}

/// Connect, discover services, and locate the Neewer write/notify
/// characteristics. Fails clearly if this isn't a Neewer light. Every platform
/// call in it is time-bounded.
pub async fn connect_and_verify(p: &Peripheral) -> std::result::Result<NeewerChars, ConnectError> {
    connect_and_discover(p).await?;
    let chars = p.characteristics();
    debug!(count = chars.len(), "discovered characteristics");
    for c in &chars {
        debug!(uuid = %c.uuid, props = ?c.properties, "  characteristic");
    }
    let find = |uuid: Uuid| chars.iter().find(|c| c.uuid == uuid).cloned();
    let Some(write) = find(*WRITE_UUID) else {
        return Err(ConnectError {
            what: "Neewer write characteristic (69400002-…) not found — not a Neewer light?".into(),
            up_for: None,
            reached: true,
        });
    };
    let notify = find(*NOTIFY_UUID);
    if notify.is_none() {
        warn!("Neewer notify characteristic (69400003-…) not found; continuing without notifications");
    }
    Ok(NeewerChars { write, notify })
}

/// Upper bound on one GATT write, read or subscribe. They normally complete in
/// milliseconds. WinRT has no limit of its own, so one it never completed would
/// freeze that light's actor for good: no flush, no probe, no reconnect.
pub const GATT_TIMEOUT: Duration = Duration::from_secs(10);

/// Await a platform GATT call, giving up after `limit`. Generic over the
/// future, so the bound is testable without a peripheral.
async fn bounded<F, T, E>(call: F, limit: Duration) -> Result<T>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(limit, call).await {
        Ok(res) => res.map_err(anyhow::Error::from),
        Err(_) => bail!("not completed within {limit:?} (hung platform BLE call)"),
    }
}

/// Write a command, choosing write-without-response when the characteristic
/// supports it (low latency, matching the real-time lighting path) and falling
/// back to write-with-response otherwise. Logs the exact bytes. Bounded by
/// [`GATT_TIMEOUT`].
pub async fn write_command(p: &Peripheral, write: &Characteristic, data: &[u8]) -> Result<()> {
    let wt = if write.properties.contains(CharPropFlags::WRITE_WITHOUT_RESPONSE) {
        WriteType::WithoutResponse
    } else {
        WriteType::WithResponse
    };
    debug!(bytes = %hexstr(data), ?wt, "BLE write");
    bounded(p.write(write, data, wt), GATT_TIMEOUT)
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
        bounded(p.write(write, chunk, wt), GATT_TIMEOUT)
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
        bounded(p.write(write, chunk, wt), GATT_TIMEOUT)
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
    bounded(p.subscribe(notify), GATT_TIMEOUT).await.context("subscribe to notify char")?;
    bounded(p.notifications(), GATT_TIMEOUT).await.context("opening notification stream")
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
    connect_and_discover(p).await?;
    let mut out = Vec::new();
    for c in p.characteristics() {
        let value = if c.properties.contains(CharPropFlags::READ) {
            bounded(p.read(&c), GATT_TIMEOUT).await.ok()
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

/// The light's last advertising RSSI (dBm), if the platform has one: there is no
/// way to read a live link's. BlueZ clears it when the light connects, so for a
/// connected light the value [`find_scanned`] returned is the one to use. For
/// the log only; it says nothing about whether the light is there.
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
    /// retry.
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
        let e = bounded(hung, limit).await.expect_err("a hung write must fail");
        assert!(format!("{e:#}").contains("hung platform BLE call"), "{e:#}");
        // A completed write passes through unchanged, success and failure alike.
        assert!(bounded(async { Ok::<(), std::io::Error>(()) }, limit).await.is_ok());
        let refused = bounded(async { Err::<(), _>(std::io::Error::other("refused")) }, limit).await;
        assert!(format!("{:#}", refused.unwrap_err()).contains("refused"));
        // Shorter than the 30 s bluez-async allows a D-Bus call, so both
        // platforms give up at the same point.
        assert!(GATT_TIMEOUT < Duration::from_secs(30));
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

    #[test]
    fn an_attempt_ends_when_the_services_are_known() {
        use Said::*;
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // The usual order: nothing yet, link up, answered, services.
        let mut a = Attempt::new(t0);
        assert!(a.hear(Connected(false), at(0)).is_none());
        assert!(a.hear(ServicesResolved(false), at(0)).is_none());
        assert!(a.hear(Connected(true), at(2)).is_none());
        assert!(a.hear(Answered(Ok(())), at(3)).is_none());
        assert!(matches!(a.hear(ServicesResolved(true), at(12)), Some(Ok(()))), "however long they take");
        // Connected already: BlueZ answers at once and announces nothing.
        let mut a = Attempt::new(t0);
        assert!(a.hear(Answered(Ok(())), at(0)).is_none());
        assert!(a.hear(Connected(true), at(0)).is_none());
        assert!(matches!(a.hear(ServicesResolved(true), at(0)), Some(Ok(()))));
        // Answered with success, and no link there: over at once.
        let mut a = Attempt::new(t0);
        assert!(a.hear(Connected(false), at(0)).is_none());
        assert!(a.hear(Answered(Ok(())), at(6)).is_none());
        let Some(Err(e)) = a.hear(Connected(false), at(6)) else { panic!("still waiting") };
        assert_eq!((e.what.as_str(), e.up_for), ("connect failed: BlueZ reported success without a link", None));
        assert!(!e.reached);
        // Services left over from an earlier link do not count without one.
        let mut a = Attempt::new(t0);
        assert!(a.hear(ServicesResolved(true), at(0)).is_none());
        assert!(matches!(a.hear(Connected(true), at(1)), Some(Ok(()))));
    }

    #[test]
    fn an_attempt_that_fails_says_whether_the_link_ever_came_up() {
        use Said::*;
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let failure = |a: &mut Attempt, said, s| match a.hear(said, at(s)) {
            Some(Err(e)) => e,
            other => panic!("{other:?}"),
        };
        // Refused before there was a link: BlueZ's own words, and no link.
        let e = failure(&mut Attempt::new(t0), Answered(Err("le-connection-abort-by-local".into())), 1);
        assert_eq!((e.to_string(), e.up_for), ("connect failed: le-connection-abort-by-local".into(), None));
        assert!(!e.reached);
        // The record deleted while connecting: over at once, not in 30 s.
        let e = failure(&mut Attempt::new(t0), Forgotten, 7);
        assert!(e.to_string().contains("deleted its record"), "{e}");
        assert_eq!(e.up_for, None);
        // Up and down again, whichever way BlueZ puts it.
        for end in [Connected(false), Answered(Err("Connection canceled".into())), Forgotten] {
            let mut a = Attempt::new(t0);
            assert!(a.hear(Connected(true), at(2)).is_none());
            let e = failure(&mut a, end, 4);
            assert_eq!(e.up_for, Some(Duration::from_secs(2)));
            assert_eq!(e.what, "the link came up and dropped again");
            assert!(e.to_string().ends_with("(the link was up for 2.0 s)"), "{e}");
            assert!(e.reached, "it held for a while, so the light has answered");
        }
        // Reported, and taken back a moment later: nobody has answered.
        let mut a = Attempt::new(t0);
        assert!(a.hear(Connected(true), at(2)).is_none());
        let Some(Err(e)) = a.hear(Connected(false), at(2) + Duration::from_millis(300)) else { panic!("still waiting") };
        assert_eq!((e.up_for, e.reached), (Some(Duration::from_millis(300)), false));
    }

    #[test]
    fn an_attempt_waits_30_s_for_a_link_and_30_more_for_the_services() {
        let t0 = Instant::now();
        let mut a = Attempt::new(t0);
        assert_eq!(a.deadline(), t0 + CONNECT_TIMEOUT);
        let e = a.timed_out(a.deadline());
        assert!(e.to_string().contains("no answer from bluetoothd within 30 s"), "{e}");
        assert_eq!(e.up_for, None);
        // Up after 21 s, the slowest a weak light has been seen to take.
        assert!(a.hear(Said::Connected(true), t0 + Duration::from_secs(21)).is_none());
        assert_eq!(a.deadline(), t0 + Duration::from_secs(21) + DISCOVER_TIMEOUT);
        let e = a.timed_out(a.deadline());
        assert_eq!((e.what.as_str(), e.up_for), ("the light did not list its services within 30 s", Some(DISCOVER_TIMEOUT)));
        assert!(!e.reached, "the link was there and nothing came over it");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_bluez_says_is_read_off_the_right_messages() {
        use dbus::arg::{PropMap, Variant};
        use dbus::Message;
        use Said::*;
        let path = "/org/bluez/hci0/dev_FA_F8_A9_B9_41_1C";
        let heard = |m| device_call::heard(m, path, 7, 8);
        let props = |pairs: &[(&str, bool)]| -> PropMap {
            pairs.iter().map(|(k, v)| (k.to_string(), Variant(Box::new(*v) as Box<dyn dbus::arg::RefArg>))).collect()
        };
        let changed = |path: &str, iface: &str, p: PropMap| {
            Message::new_signal(path, "org.freedesktop.DBus.Properties", "PropertiesChanged")
                .unwrap()
                .append3(iface, p, Vec::<String>::new())
        };
        let dev = "org.bluez.Device1";
        assert_eq!(heard(changed(path, dev, props(&[("Connected", true)]))), [Connected(true)]);
        assert_eq!(
            heard(changed(path, dev, props(&[("ServicesResolved", false), ("Connected", false)]))),
            [Connected(false), ServicesResolved(false)]
        );
        // Another device, another interface, another property: nothing.
        assert_eq!(heard(changed("/org/bluez/hci0/dev_X", dev, props(&[("Connected", true)]))), []);
        assert_eq!(heard(changed(path, "org.bluez.Battery1", props(&[("Connected", true)]))), []);
        assert_eq!(heard(changed(path, dev, props(&[("Paired", true)]))), []);
        // The record deleted: ours, with its Device1 interface.
        let removed = |path: &str, ifaces: Vec<&str>| {
            Message::new_signal("/", "org.freedesktop.DBus.ObjectManager", "InterfacesRemoved")
                .unwrap()
                .append2(dbus::Path::from(path.to_string()), ifaces)
        };
        assert_eq!(heard(removed(path, vec!["org.freedesktop.DBus.Properties", dev])), [Forgotten]);
        assert_eq!(heard(removed("/org/bluez/hci0/dev_X", vec![dev])), []);
        assert_eq!(heard(removed(path, vec!["org.bluez.Battery1"])), []);
        // The two calls' answers are told apart by their serials.
        let call = |serial| {
            let mut m = Message::new_method_call("org.bluez", path, dev, "Connect").unwrap();
            m.set_serial(serial);
            m
        };
        assert_eq!(heard(call(7).method_return()), [Answered(Ok(()))]);
        assert_eq!(heard(call(9).method_return()), []);
        let state = call(8).method_return().append1(props(&[("Connected", true), ("ServicesResolved", true)]));
        assert_eq!(heard(state), [Connected(true), ServicesResolved(true)]);
        // BlueZ was restarted meanwhile and has never heard of the device.
        let unknown = call(8).error(&"org.freedesktop.DBus.Error.UnknownObject".into(), c"Method doesn't exist");
        assert_eq!(heard(unknown), [Forgotten]);
        let refused = call(7).error(&"org.bluez.Error.Failed".into(), c"le-connection-abort-by-local");
        assert_eq!(heard(refused), [Answered(Err("le-connection-abort-by-local".into()))]);
    }

    #[test]
    fn only_silence_leaves_a_connection_state_unknown() {
        for silent in [
            "Timeout waiting for reply",
            "Did not receive a reply. Possible causes include: the remote application did not send a reply",
            "The maximum number of pending replies per connection has been reached",
        ] {
            assert!(is_silence(&anyhow::anyhow!("{silent}").context("reading the connection state")), "{silent}");
        }
        // BlueZ's answer for a light whose record it has deleted.
        for answer in [
            "Method \"GetAll\" with signature \"s\" on interface \"org.freedesktop.DBus.Properties\" doesn't exist",
            "The name org.bluez was not provided by any .service files",
        ] {
            assert!(!is_silence(&anyhow::anyhow!("{answer}")), "{answer}");
        }
    }

    fn listed(infos: &[(&str, Option<u8>)]) -> Vec<ListedAdapter<()>> {
        infos
            .iter()
            .map(|(info, address)| ListedAdapter {
                adapter: (),
                info: info.to_string(),
                address: address.map(|last| [0, 1, 2, 3, 4, last]),
            })
            .collect()
    }

    #[test]
    fn adapters_are_numbered_in_a_fixed_order() {
        // The library walks a hash map, so any order can come in.
        let mut l = listed(&[("hci10 (x)", None), ("hci1 (x)", None), ("hci0 (x)", None), ("WinRT", None)]);
        in_order(&mut l);
        let order: Vec<&str> = l.iter().map(|l| l.info.as_str()).collect();
        assert_eq!(order, ["hci0 (x)", "hci1 (x)", "hci10 (x)", "WinRT"]);
    }

    #[test]
    fn the_adapter_setting_never_guesses() {
        let l = listed(&[("hci0 (usb:v1D6B)", Some(5)), ("hci1 (usb:v1D6B)", Some(6)), ("hci10 (usb:v1D6B)", Some(7))]);
        assert_eq!(choose("default", &l), Some(0));
        assert_eq!(choose("1", &l), Some(1));
        assert_eq!(choose("hci10", &l), Some(2));
        assert_eq!(choose("HCI1", &l), Some(1), "the exact id before part of a longer one");
        assert_eq!(choose("hci", &l), Some(0));
        for spelling in ["00:01:02:03:04:06", "00-01-02-03-04-06", "000102030406"] {
            assert_eq!(choose(spelling, &l), Some(1), "{spelling}");
        }
        // Not there: no adapter, rather than some other one.
        for missing in ["3", "hci2", "00:01:02:03:04:FF", "Intel"] {
            assert_eq!(choose(missing, &l), None, "{missing}");
        }
        assert_eq!(choose("default", &listed(&[])), None);
        // Windows has one, with neither number nor address.
        assert_eq!(choose("winrt", &listed(&[("WinRT", None)])), Some(0));
    }

    #[test]
    fn a_missing_adapter_says_which_ones_there_are() {
        let e: anyhow::Error =
            NoAdapter::Unmatched { selector: "hci3".into(), present: vec!["hci0 (x) 00:01:02:03:04:05".into()] }.into();
        assert!(is_no_adapter(&e), "the service waits for it to appear");
        assert!(e.to_string().contains("hci3") && e.to_string().contains("00:01:02:03:04:05"), "{e}");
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
        let _ = stack.has_adapter("default").await;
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
        let _ = stack.has_adapter("default").await;
        assert!(stack.socket.is_some());
        assert_eq!(mine(), before + 1);
        stack.rebuild();
    }

    #[test]
    fn bus_poisoning_is_recognised_anywhere_in_the_chain() {
        // The exact text dbus-daemon returns (bus/connection.c), as it arrives:
        // wrapped in the listing's context.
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

        // A listing failure keeps its cause in the chain, where a poisoned
        // session's refusal is still visible to `is_bus_poisoned`.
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
        // hci0 gone, the same dongle back as hci1.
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
