//! What the Linux kernel knows about the Bluetooth adapter, below BlueZ.
//!
//! BlueZ can say a light is connected when it is not, and accept writes and
//! scans that go nowhere. The kernel's own numbers cannot be fooled that way:
//! packets and commands sent ([`counters`]), the connections it holds
//! ([`connections`], what `hcitool con` prints), and the advertising reports
//! and links the controller hands up ([`count_adverts`]). Reading them asks the
//! controller nothing, so it works on one that has stopped answering. Only
//! [`link_signal`] and [`hang_up`] do ask it something.
//!
//! Linux only. Elsewhere there is nothing to read, and the checks built on this
//! stay off.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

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

/// The kernel's device index for a BlueZ adapter id such as `hci0`.
pub fn hci_index(adapter_id: &str) -> Option<u16> {
    adapter_id.strip_prefix("hci")?.parse().ok()
}

/// How many advertising reports the controller has handed up, kept by
/// [`count_adverts`].
#[derive(Debug, Default)]
pub struct Adverts {
    count: AtomicU64,
    /// The socket is open and checked to let the reports through.
    listening: AtomicBool,
}

impl Adverts {
    /// The count so far, only good for telling whether it has moved. `None`
    /// while nothing is counting: a count that stands still would look like a
    /// controller that hears nothing.
    pub fn count(&self) -> Option<u64> {
        self.listening.load(Ordering::Relaxed).then(|| self.count.load(Ordering::Relaxed))
    }
}

/// Count adapter `index`'s advertising reports into `adverts`, and note in
/// `heard` every configured light among them. The links it reports go into
/// [`crate::leftover::REPORTED`]. Never returns.
pub async fn count_adverts(adapter: &str, index: u16, adverts: &Adverts, heard: &Heard) {
    platform::count_adverts(adapter, index, adverts, heard).await
}

/// Adapter `index`'s packet counters. `Ok(None)` = no such adapter.
pub fn counters(index: u16) -> std::io::Result<Option<Counters>> {
    platform::counters(index)
}

/// Adapter `index`'s connection list. `Ok(None)` = no such adapter.
pub fn connections(index: u16) -> std::io::Result<Option<Vec<KernelConn>>> {
    platform::connections(index)
}

/// How strongly the adapter hears a connected light right now, in dBm. `None`
/// if the kernel holds no connection to it, or the controller cannot say. The
/// platform's own reading is of advertisements, which stop on connect.
///
/// One small command to the controller, about 25 ms (measured on the StarTech
/// dongle, 2026-12-23). Linux only, and needs CAP_NET_ADMIN.
pub async fn link_signal(index: u16, mac: [u8; 6]) -> std::io::Result<Option<i16>> {
    tokio::task::spawn_blocking(move || platform::link_signal(index, mac)).await.map_err(std::io::Error::other)?
}

/// Close the connection `handle`, one that the kernel knows nothing about, if the
/// controller still holds it. `Ok(false)`: it does not.
///
/// The kernel would not do it, so two commands go to the controller past it: is
/// that link still up (it answers with its signal), and then the end of it. Not
/// while the kernel is connecting or disconnecting somebody, or has that handle in
/// its list after all: [`std::io::ErrorKind::WouldBlock`]. It waits for the end of
/// a connect by the last command it sent, and one from outside takes that place
/// (`sent_cmd` in `net/bluetooth/hci_core.c`): the next light could not connect.
///
/// Linux only, and needs CAP_NET_RAW.
pub async fn hang_up(index: u16, handle: u16) -> std::io::Result<bool> {
    tokio::task::spawn_blocking(move || platform::hang_up(index, handle)).await.map_err(std::io::Error::other)?
}

/// Adapter `index`'s own Bluetooth address, most significant byte first.
pub fn adapter_address(index: u16) -> Option<[u8; 6]> {
    platform::adapter_address(index)
}

/// HCI packet type of an event, the first byte of everything a raw HCI socket
/// delivers.
const HCI_EVENT_PKT: u8 = 0x04;
/// The LE Meta event, which carries every LE advertising report.
const EVT_LE_META: u8 = 0x3E;
/// Disconnection Complete.
const EVT_DISCONNECTED: u8 = 0x05;
/// LE Connection Complete, LE Enhanced Connection Complete and its second version
/// (Core spec Vol 4 Part E 7.7.65.1, .10 and .41). They begin alike.
const CONNECTED_SUBEVENTS: [u8; 3] = [0x01, 0x0A, 0x29];
/// LE Advertising Report, LE Directed Advertising Report, LE Extended
/// Advertising Report (Core spec Vol 4 Part E 7.7.65.2 / .11 / .13). The
/// StarTech and the UB500 both use the extended form.
const ADV_SUBEVENTS: [u8; 3] = [0x02, 0x0B, 0x0D];

/// Whether one packet read from a raw HCI socket is an advertising report.
/// Pure: `[type, event, length, subevent, ...]`.
pub fn is_adv_report(packet: &[u8]) -> bool {
    matches!(packet, [HCI_EVENT_PKT, EVT_LE_META, _, sub, ..] if ADV_SUBEVENTS.contains(sub))
}

/// What the controller says about a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEvent {
    /// It is up. `mac` in config byte order.
    Made { handle: u16, mac: [u8; 6] },
    Ended { handle: u16 },
}

/// What one packet read from a raw HCI socket says about a link, if anything. An
/// attempt that failed, to connect or to disconnect, is no news. Pure.
pub fn link_event(packet: &[u8]) -> Option<LinkEvent> {
    match packet {
        // Subevent, status, handle, role, address type, address.
        [HCI_EVENT_PKT, EVT_LE_META, _, sub, 0, lo, hi, _, _, addr @ ..] if CONNECTED_SUBEVENTS.contains(sub) => {
            let mut mac: [u8; 6] = addr.get(..6)?.try_into().ok()?;
            mac.reverse();
            Some(LinkEvent::Made { handle: u16::from_le_bytes([*lo, *hi]), mac })
        }
        [HCI_EVENT_PKT, EVT_DISCONNECTED, _, 0, lo, hi, ..] => {
            Some(LinkEvent::Ended { handle: u16::from_le_bytes([*lo, *hi]) })
        }
        _ => None,
    }
}

/// The advertisers in one packet read from a raw HCI socket: address, in the
/// controller's byte order (least significant byte first), and how strongly it
/// was heard in dBm, if the controller says. One advertising event can carry
/// several reports; anything else yields none. Pure.
pub fn adv_reports(packet: &[u8]) -> Vec<([u8; 6], Option<i16>)> {
    let &[HCI_EVENT_PKT, EVT_LE_META, _, sub, count, ..] = packet else { return Vec::new() };
    let mut found = Vec::new();
    let mut at = 5;
    for _ in 0..count {
        // Each report starts with its event type (1 byte, 2 in the extended
        // form) and the address type; then the address.
        let (addr_at, len) = match sub {
            // Legacy: type, address type, address, data length, data, RSSI.
            0x02 => (at + 2, packet.get(at + 8).map(|&n| 10 + usize::from(n))),
            // Directed: a fixed 16 bytes, RSSI last.
            0x0B => (at + 2, Some(16)),
            // Extended: 24 fixed bytes, the last of them the data length, then the data.
            0x0D => (at + 3, packet.get(at + 23).map(|&n| 24 + usize::from(n))),
            _ => return found,
        };
        let (Some(addr), Some(len)) = (packet.get(addr_at..addr_at + 6), len) else { break };
        // Extended: RSSI follows the address, two PHYs, the set id and the power.
        let rssi_at = if sub == 0x0D { at + 13 } else { at + len - 1 };
        // 127 = not available (Core spec Vol 4 Part E 7.7.65.13).
        let rssi = packet.get(rssi_at).map(|&b| i16::from(b as i8)).filter(|r| *r != 127);
        found.push((addr.try_into().expect("six bytes"), rssi));
        at += len;
    }
    found
}

/// When each configured light was last heard advertising, as the controller
/// reported it (the raw HCI socket, below BlueZ). Tells a light that has gone
/// quiet (switched off, battery flat, out of range) from one that is right
/// there but cannot be connected to: only the second is the stack's fault. And
/// how strongly, for the web page: a light whose link does not last has no other
/// reading.
#[derive(Debug, Default)]
pub struct Heard {
    /// The configured lights, in the controller's byte order.
    watched: Vec<[u8; 6]>,
    last: Mutex<HashMap<[u8; 6], Report>>,
    listening: AtomicBool,
}

/// When a light was heard, and how strongly in dBm.
type Report = (Instant, Option<i16>);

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
        Self { watched, last: Default::default(), listening: AtomicBool::new(false) }
    }

    /// Whether the controller's reports are being read at all. When they are
    /// not (off Linux, no permission), silence says nothing about a light.
    pub fn listening(&self) -> bool {
        self.listening.load(Ordering::Relaxed)
    }

    /// Reading the reports has started, or stopped.
    pub fn set_listening(&self, on: bool) {
        self.listening.store(on, Ordering::Relaxed);
    }

    /// Note every configured light advertising in `packet`, heard at `now`.
    pub fn note(&self, packet: &[u8], now: Instant) {
        let mut last = None;
        for (addr, rssi) in adv_reports(packet) {
            if self.watched.contains(&addr) {
                last.get_or_insert_with(|| self.last.lock().unwrap_or_else(|p| p.into_inner()))
                    .insert(addr, (now, rssi));
            }
        }
    }

    /// When the light with config MAC `mac` was last heard, if ever.
    pub fn last(&self, mac: [u8; 6]) -> Option<Instant> {
        self.report(mac).map(|(at, _)| at)
    }

    /// How strongly it was heard then, in dBm.
    pub fn signal(&self, mac: [u8; 6]) -> Option<(Instant, i16)> {
        self.report(mac).and_then(|(at, rssi)| Some((at, rssi?)))
    }

    fn report(&self, mut mac: [u8; 6]) -> Option<Report> {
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

#[cfg(target_os = "linux")]
mod platform {
    use std::io;
    use std::mem::size_of;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use tokio::io::unix::AsyncFd;
    use tracing::{debug, info, warn};

    use super::{Adverts, Counters, Heard};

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

    /// A raw HCI socket, with `flags` on top of close-on-exec.
    fn hci_socket(flags: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: plain socket(2) with constant arguments; the result is checked.
        let fd = unsafe { libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC | flags, BTPROTO_HCI) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created, checked, and is owned by nothing else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Adapter `index`'s entry in the kernel. `Ok(None)` = no such adapter. The
    /// kernel answers from memory without talking to the controller, so this
    /// returns at once even with the controller stalled, and needs no privilege.
    fn dev_info(index: u16) -> io::Result<Option<DevInfo>> {
        let sock = hci_socket(0)?;
        let mut info = DevInfo { dev_id: index, ..DevInfo::default() };
        // SAFETY: `info` is a live, exclusively borrowed `struct hci_dev_info`
        // (its layout is pinned by a test), which is what HCIGETDEVINFO fills.
        let rc = unsafe { libc::ioctl(sock.as_raw_fd(), HCIGETDEVINFO, &mut info as *mut DevInfo) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENODEV) { Ok(None) } else { Err(e) };
        }
        Ok(Some(info))
    }

    pub fn counters(index: u16) -> io::Result<Option<Counters>> {
        let mut read = read_counters(index)?;
        if let Some(c) = &mut read {
            let mut own = own_commands();
            if !own.asking || own.shown.is_none() {
                own.shown = Some(c.cmd_tx.wrapping_sub(own.sent));
            }
            c.cmd_tx = own.shown.unwrap_or(c.cmd_tx);
        }
        Ok(read)
    }

    /// Commands that only [`as_own`] had sent. [`counters`] leaves them out: the
    /// check for a stuck discovery takes any command as a sign that scans reach
    /// the controller, and reading a signal strength is no such sign.
    struct Own {
        sent: u32,
        /// One is under way. It can take seconds if the controller does not
        /// answer, and nobody waits for it: until it is known what was sent, the
        /// count stands still.
        asking: bool,
        /// What [`counters`] last made of the count.
        shown: Option<u32>,
    }

    fn own_commands() -> std::sync::MutexGuard<'static, Own> {
        static OWN: std::sync::Mutex<Own> = std::sync::Mutex::new(Own { sent: 0, asking: false, shown: None });
        OWN.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Do `work`, which has the controller asked something, and keep that out of
    /// [`counters`].
    fn as_own<T>(index: u16, work: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        /// One at a time, or they would count each other's commands.
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _turn = TURN.lock().unwrap_or_else(|p| p.into_inner());
        let before = read_counters(index)?;
        own_commands().asking = true;
        let done = work();
        let after = read_counters(index);
        let mut own = own_commands();
        if let (Some(before), Ok(Some(after))) = (before, after) {
            own.sent = own.sent.wrapping_add(after.cmd_tx.wrapping_sub(before.cmd_tx));
        }
        own.asking = false;
        done
    }

    fn read_counters(index: u16) -> io::Result<Option<Counters>> {
        Ok(dev_info(index)?.map(|info| Counters {
            acl_tx: info.stat.acl_tx,
            acl_rx: info.stat.acl_rx,
            cmd_tx: info.stat.cmd_tx,
            inquiry: info.flags & (1 << HCI_INQUIRY) != 0,
        }))
    }

    pub fn adapter_address(index: u16) -> Option<[u8; 6]> {
        let mut address = dev_info(index).ok()??.bdaddr;
        address.reverse();
        (address != [0; 6]).then_some(address)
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
        let sock = hci_socket(0)?;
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

    /// `HCI_CHANNEL_CONTROL`: the kernel's Bluetooth management interface, the
    /// one bluetoothd itself uses (`doc/mgmt-api.txt` in BlueZ).
    const HCI_CHANNEL_CONTROL: u16 = 3;
    /// "Get Connection Information", and the two events that can answer it.
    const MGMT_GET_CONN_INFO: u16 = 0x0031;
    const MGMT_COMMAND_COMPLETE: u16 = 0x0001;
    const MGMT_COMMAND_STATUS: u16 = 0x0002;
    /// How long the controller may take. It normally answers in 25 ms; the
    /// kernel gives up on a command after 2 s.
    const ANSWER_TIMEOUT: Duration = Duration::from_millis(2500);

    /// The request for `mac` (config byte order). `random` is the address type
    /// (LE Random, else LE Public).
    pub(super) fn signal_request(index: u16, mac: [u8; 6], random: bool) -> Vec<u8> {
        let mut req = Vec::with_capacity(13);
        for v in [MGMT_GET_CONN_INFO, index, 7] {
            req.extend_from_slice(&v.to_le_bytes());
        }
        req.extend(mac.iter().rev());
        req.push(if random { 2 } else { 1 });
        req
    }

    /// What one packet from the management socket says about our request.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum SignalAnswer {
        /// Somebody else's news.
        Unrelated,
        Signal(i8),
        /// Refused, with the interface's status code.
        Refused(u8),
    }

    pub(super) fn signal_answer(packet: &[u8]) -> SignalAnswer {
        let word = |at: usize| packet.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        // Event, adapter and length, then the command it answers and a status.
        let (Some(event), Some(command), Some(&status)) = (word(0), word(6), packet.get(8)) else {
            return SignalAnswer::Unrelated;
        };
        if command != MGMT_GET_CONN_INFO {
            return SignalAnswer::Unrelated;
        }
        match (event, status, packet.get(16)) {
            // The address (7 bytes) comes between the status and the signal.
            (MGMT_COMMAND_COMPLETE, 0, Some(&signal)) => SignalAnswer::Signal(signal as i8),
            (MGMT_COMMAND_COMPLETE | MGMT_COMMAND_STATUS, status, _) => SignalAnswer::Refused(status),
            _ => SignalAnswer::Unrelated,
        }
    }

    /// See [`super::link_signal`]. Blocks for as long as the controller takes.
    pub fn link_signal(index: u16, mac: [u8; 6]) -> io::Result<Option<i16>> {
        as_own(index, || {
            // Every Neewer light seen so far has a random static address, which
            // has its top two bits set; the other kind is only the second guess.
            let random = mac[0] & 0xC0 == 0xC0;
            match ask_signal(index, mac, random) {
                Ok(None) => ask_signal(index, mac, !random),
                read => read,
            }
        })
    }

    fn ask_signal(index: u16, mac: [u8; 6], random: bool) -> io::Result<Option<i16>> {
        let sock = hci_socket(0)?;
        // The management channel belongs to no adapter; the request names one.
        bind(&sock, HCI_DEV_NONE, HCI_CHANNEL_CONTROL)?;
        let answer = |p: &[u8]| match signal_answer(p) {
            SignalAnswer::Unrelated => None,
            answer => Some(answer),
        };
        match ask(&sock, &signal_request(index, mac, random), answer)? {
            // 127: the controller has no reading.
            SignalAnswer::Signal(127) => Ok(None),
            SignalAnswer::Signal(dbm) => Ok(Some(i16::from(dbm))),
            // "Not Connected".
            SignalAnswer::Refused(0x02) => Ok(None),
            // "Permission Denied".
            SignalAnswer::Refused(0x14) => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            SignalAnswer::Refused(status) => {
                Err(io::Error::other(format!("the kernel refused it (status 0x{status:02x})")))
            }
            SignalAnswer::Unrelated => unreachable!("filtered out above"),
        }
    }

    /// HCI packet type of a command.
    const HCI_COMMAND_PKT: u8 = 0x01;
    const EVT_COMMAND_COMPLETE: u8 = 0x0E;
    const EVT_COMMAND_STATUS: u8 = 0x0F;
    /// Read RSSI and Disconnect (Core spec Vol 4 Part E 7.5.4, 7.1.6). Both begin
    /// with a connection's handle.
    pub(super) const READ_RSSI: u16 = 0x1405;
    pub(super) const DISCONNECT: u16 = 0x0406;
    /// "Remote User Terminated Connection", which is what the kernel gives too.
    const REASON: u8 = 0x13;
    /// "Unknown Connection Identifier".
    const NO_SUCH_LINK: u8 = 0x02;

    pub(super) fn command(opcode: u16, parameters: &[u8]) -> Vec<u8> {
        let mut c = vec![HCI_COMMAND_PKT];
        c.extend(opcode.to_le_bytes());
        c.push(parameters.len() as u8);
        c.extend(parameters);
        c
    }

    /// The status in the controller's answer to command `opcode`. `None`: somebody
    /// else's news.
    pub(super) fn command_status(packet: &[u8], opcode: u16) -> Option<u8> {
        let (status, answers) = match packet {
            [super::HCI_EVENT_PKT, EVT_COMMAND_COMPLETE, _, _, lo, hi, status, ..] => (*status, [*lo, *hi]),
            [super::HCI_EVENT_PKT, EVT_COMMAND_STATUS, _, status, _, lo, hi, ..] => (*status, [*lo, *hi]),
            _ => return None,
        };
        (u16::from_le_bytes(answers) == opcode).then_some(status)
    }

    /// Have the controller carry out a command, and return the status it answers
    /// with.
    fn command_controller(index: u16, opcode: u16, parameters: &[u8]) -> io::Result<u8> {
        let sock = hci_socket(0)?;
        bind(&sock, index, HCI_CHANNEL_RAW)?;
        let events = 1 << EVT_COMMAND_COMPLETE | 1 << EVT_COMMAND_STATUS;
        set_filter(&sock, &HciFilter { type_mask: 1 << super::HCI_EVENT_PKT, event_mask: [events, 0], opcode: opcode.to_le() })?;
        ask(&sock, &command(opcode, parameters), |p| command_status(p, opcode))
    }

    /// See [`super::hang_up`]. Blocks for as long as the controller takes.
    pub fn hang_up(index: u16, handle: u16) -> io::Result<bool> {
        if index == HCI_DEV_NONE {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        let parameters = [handle.to_le_bytes()[0], handle.to_le_bytes()[1], REASON];
        as_own(index, || {
            for (opcode, parameters) in [(READ_RSSI, &parameters[..2]), (DISCONNECT, &parameters[..])] {
                let known = connections(index)?.unwrap_or_default();
                if !crate::links::settled(&known) || known.iter().any(|c| c.handle == handle) {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "the kernel is busy with a connection"));
                }
                match command_controller(index, opcode, parameters)? {
                    0 => {}
                    NO_SUCH_LINK => return Ok(false),
                    status => return Err(io::Error::other(format!("the controller refused it (status 0x{status:02x})"))),
                }
            }
            Ok(true)
        })
    }

    fn bind(sock: &OwnedFd, dev: u16, channel: u16) -> io::Result<()> {
        let addr = SockAddrHci { family: libc::AF_BLUETOOTH as libc::sa_family_t, dev, channel };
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
        Ok(())
    }

    fn set_filter(sock: &OwnedFd, want: &HciFilter) -> io::Result<()> {
        // SAFETY: `want` is a live `struct hci_ufilter` and the length is its size.
        let rc = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                SOL_HCI,
                HCI_FILTER,
                want as *const HciFilter as *const libc::c_void,
                size_of::<HciFilter>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Send `request` on `sock`, and read until `answer` makes something of a
    /// packet or [`ANSWER_TIMEOUT`] is over.
    fn ask<T>(sock: &OwnedFd, request: &[u8], answer: impl Fn(&[u8]) -> Option<T>) -> io::Result<T> {
        // SAFETY: `request` is a live buffer of the length given.
        let sent = unsafe { libc::write(sock.as_raw_fd(), request.as_ptr().cast(), request.len()) };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        let until = std::time::Instant::now() + ANSWER_TIMEOUT;
        let mut buf = [0u8; 512];
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the controller did not answer"));
            }
            let mut wait = libc::pollfd { fd: sock.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: `wait` is one live, exclusively borrowed `struct pollfd`.
            let ready = unsafe { libc::poll(&mut wait, 1, left.as_millis().max(1) as libc::c_int) };
            if ready < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if ready == 0 {
                continue;
            }
            // SAFETY: `buf` is a live, exclusively borrowed buffer of the length given.
            let n = unsafe { libc::read(sock.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(answer) = answer(&buf[..n as usize]) {
                return Ok(answer);
            }
        }
    }

    /// Events only, and of those LE Meta (adverts, new links) and the end of a link.
    pub(super) fn wanted_events() -> HciFilter {
        let mut event_mask = [0u32; 2];
        for ev in [super::EVT_LE_META, super::EVT_DISCONNECTED] {
            event_mask[usize::from(ev >> 5)] |= 1 << (ev & 31);
        }
        HciFilter { type_mask: 1 << super::HCI_EVENT_PKT, event_mask, opcode: 0 }
    }

    /// Whether `f` still lets LE Meta events through. The kernel silently masks
    /// a filter down to a "safe" set for a socket opened without CAP_NET_RAW,
    /// and LE Meta is not in that set: such a socket would read nothing, and a
    /// working controller would look deaf.
    pub(super) fn passes_le_meta(f: &HciFilter) -> bool {
        let want = wanted_events();
        f.type_mask & want.type_mask != 0 && f.event_mask[1] & want.event_mask[1] != 0
    }

    /// `HCI_DEV_NONE`: bound to this, a raw socket hears EVERY adapter.
    const HCI_DEV_NONE: u16 = 0xFFFF;

    fn open(index: u16) -> io::Result<OwnedFd> {
        if index == HCI_DEV_NONE {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        let sock = hci_socket(libc::SOCK_NONBLOCK)?;
        bind(&sock, index, HCI_CHANNEL_RAW)?;
        set_filter(&sock, &wanted_events())?;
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

    /// Hand the socket to tokio, to be woken when there is something to read.
    fn register(sock: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
        // SAFETY: an `OwnedFd` is open, is always the same descriptor, and is
        // closed only when it is dropped, which is with the `AsyncFd`.
        unsafe { AsyncFd::register(sock) }.map_err(io::Error::from)
    }

    pub async fn count_adverts(adapter: &str, index: u16, adverts: &Adverts, heard: &Heard) {
        let mut complained = false;
        loop {
            match open(index).and_then(register) {
                Ok(fd) => {
                    if std::mem::take(&mut complained) {
                        info!(adapter = %adapter, "the controller's advertising reports can be counted again");
                    }
                    adverts.listening.store(true, Ordering::Relaxed);
                    heard.set_listening(true);
                    let e = read_reports(&fd, index, adverts, heard).await;
                    adverts.listening.store(false, Ordering::Relaxed);
                    heard.set_listening(false);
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
                            "cannot count the controller's advertising reports: a controller that \
                             stops hearing, and a light that is there but cannot connect, will not be \
                             noticed until this clears"
                        );
                    }
                }
            }
            tokio::time::sleep(REOPEN_AFTER).await;
        }
    }

    /// Count reports until the socket fails; returns why it did.
    async fn read_reports(fd: &AsyncFd<OwnedFd>, index: u16, adverts: &Adverts, heard: &Heard) -> io::Error {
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
                        adverts.count.fetch_add(1, Ordering::Relaxed);
                        heard.note(&buf[..n], crate::clock::now());
                    } else {
                        crate::leftover::REPORTED.note(index, &buf[..n], crate::clock::now());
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

    use super::{Adverts, Counters, Heard, KernelConn};

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "this exists only on Linux"))
    }

    pub fn counters(_index: u16) -> io::Result<Option<Counters>> {
        unsupported()
    }

    pub fn connections(_index: u16) -> io::Result<Option<Vec<KernelConn>>> {
        unsupported()
    }

    pub fn link_signal(_index: u16, _mac: [u8; 6]) -> io::Result<Option<i16>> {
        unsupported()
    }

    pub fn hang_up(_index: u16, _handle: u16) -> io::Result<bool> {
        unsupported()
    }

    pub fn adapter_address(_index: u16) -> Option<[u8; 6]> {
        None
    }

    pub async fn count_adverts(_adapter: &str, _index: u16, _adverts: &Adverts, _heard: &Heard) {
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn hci_index_is_the_number_in_a_bluez_adapter_id() {
        assert_eq!(hci_index("hci0"), Some(0));
        assert_eq!(hci_index("hci12"), Some(12));
        for bad in ["", "hci", "hci-1", "bt0", "hci0 (usb:v1D6B)", "WinRT"] {
            assert_eq!(hci_index(bad), None, "{bad:?}");
        }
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
            KernelConn { addr: [0xF2, 0x43, 0xCF, 0xE2, 0x23, 0xD2], handle: 19, state: crate::links::BT_DISCONN }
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

    fn adv_addresses(packet: &[u8]) -> Vec<[u8; 6]> {
        adv_reports(packet).into_iter().map(|(addr, _)| addr).collect()
    }

    #[test]
    fn a_report_says_how_strongly_it_was_heard() {
        let signals = |p: &[u8]| adv_reports(p).into_iter().map(|r| r.1).collect::<Vec<_>>();
        let extended = |rssi: u8, data: &[u8]| {
            let mut r = ext_report(TL, data);
            r[13] = rssi;
            r
        };
        assert_eq!(signals(&event(0x0D, &[extended(0xB0, &[1, 2, 3]), extended(0x7F, &[])])), [Some(-80), None]);
        let legacy = [&[0x00, 0x01][..], &TL, &[2, 7, 7, 0xC4]].concat();
        assert_eq!(signals(&event(0x02, &[legacy.clone(), legacy])), [Some(-60), Some(-60)]);
        let directed = [&[0x01, 0x01][..], &TL, &[0x01, 9, 9, 9, 9, 9, 9, 0xA6]].concat();
        assert_eq!(signals(&event(0x0B, &[directed])), [Some(-90)]);
        // Cut off before its end.
        let short = event(0x02, &[[&[0x00, 0x01][..], &TL, &[2, 7]].concat()]);
        assert_eq!(signals(&short), [None]);

        let mut mac = TL;
        mac.reverse();
        let heard = Heard::new([mac]);
        let now = Instant::now();
        assert_eq!(heard.signal(mac), None);
        heard.note(&event(0x0D, &[extended(0xB0, &[])]), now);
        assert_eq!((heard.last(mac), heard.signal(mac)), (Some(now), Some((now, -80))));
        heard.note(&event(0x0D, &[extended(0x7F, &[])]), now);
        assert_eq!((heard.last(mac), heard.signal(mac)), (Some(now), None));
    }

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
    fn a_signal_strength_is_asked_for_and_understood() {
        use platform::{signal_answer, signal_request, SignalAnswer};
        let mac = [0xD6, 0x50, 0xF2, 0xF6, 0xBB, 0x1B];
        // Opcode 0x0031, hci1, 7 bytes: the address backwards, LE Random.
        assert_eq!(
            signal_request(1, mac, true),
            [0x31, 0, 1, 0, 7, 0, 0x1B, 0xBB, 0xF6, 0xF2, 0x50, 0xD6, 2]
        );
        assert_eq!(signal_request(0, mac, false)[12], 1);
        // Command Complete, success: address, type, signal -51, two powers.
        let mut p = vec![0x01, 0, 0, 0, 13, 0, 0x31, 0, 0, 0x1B, 0xBB, 0xF6, 0xF2, 0x50, 0xD6, 2, 0xCD, 0, 0];
        assert_eq!(signal_answer(&p), SignalAnswer::Signal(-51));
        p[8] = 0x02;
        assert_eq!(signal_answer(&p), SignalAnswer::Refused(2));
        // Command Status carries only the refusal.
        assert_eq!(signal_answer(&[0x02, 0, 0, 0, 3, 0, 0x31, 0, 0x14]), SignalAnswer::Refused(0x14));
        // Anything else on the socket is not for us, and nothing is too short.
        assert_eq!(signal_answer(&[0x01, 0, 0, 0, 3, 0, 0x05, 0, 0]), SignalAnswer::Unrelated);
        assert_eq!(signal_answer(&[0x0B, 0, 0, 0, 13, 0, 0x1B, 0xBB, 0xF6, 0xF2]), SignalAnswer::Unrelated);
        for n in 0..p.len() {
            assert_ne!(signal_answer(&p[..n]), SignalAnswer::Signal(-51));
        }
        // No such adapter: an error, not a hang.
        assert!(platform::link_signal(0xFFF0, mac).is_err());
    }

    #[test]
    fn links_come_and_go_as_the_controller_says() {
        const MAC: [u8; 6] = [0xC0, 0xFF, 0xEE, 0x11, 0x22, 0x33];
        // LE Enhanced Connection Complete as the RTL8761B sends it.
        let mut p = vec![0x04, 0x3E, 0x1F, 0x0A, 0x00, 0x13, 0x00, 0x00, 0x01, 0x33, 0x22, 0x11, 0xEE, 0xFF, 0xC0];
        p.resize(34, 0);
        let made = Some(LinkEvent::Made { handle: 19, mac: MAC });
        assert_eq!(link_event(&p), made);
        for (sub, want) in [(0x01, made), (0x29, made), (0x03, None), (0x0D, None)] {
            p[3] = sub;
            assert_eq!(link_event(&p), want, "subevent {sub:#x}");
        }
        // "Connection Failed to be Established", and one cut short.
        p[3] = 0x0A;
        assert_eq!(link_event(&p[..14]), None);
        p[4] = 0x3E;
        assert_eq!(link_event(&p), None);

        assert_eq!(link_event(&[0x04, 0x05, 4, 0, 0x13, 0, 0x08]), Some(LinkEvent::Ended { handle: 19 }));
        assert_eq!(link_event(&[0x04, 0x05, 4, 0x0C, 0x13, 0, 0x08]), None, "it did not come to that");
        for other in [&[][..], &[0x04], &[0x04, 0x05, 4, 0], &[0x02, 0x05, 4, 0, 0x13, 0, 8]] {
            assert_eq!(link_event(other), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_controller_is_asked_in_its_own_words() {
        use platform::{command, command_status, DISCONNECT, READ_RSSI};
        assert_eq!(command(READ_RSSI, &[19, 0]), [0x01, 0x05, 0x14, 0x02, 19, 0]);
        assert_eq!(command(DISCONNECT, &[19, 0, 0x13]), [0x01, 0x06, 0x04, 0x03, 19, 0, 0x13]);
        // As they came from the StarTech dongle on 2026-12-30.
        assert_eq!(command_status(&[0x04, 0x0E, 7, 2, 0x05, 0x14, 0x00, 0x13, 0x00, 0xAA], READ_RSSI), Some(0));
        assert_eq!(command_status(&[0x04, 0x0E, 7, 2, 0x05, 0x14, 0x02, 0x14, 0x00, 0x00], READ_RSSI), Some(2));
        assert_eq!(command_status(&[0x04, 0x0F, 4, 0x00, 2, 0x06, 0x04], DISCONNECT), Some(0));
        assert_eq!(command_status(&[0x04, 0x0F, 4, 0x00, 2, 0x06, 0x04], READ_RSSI), None);
        assert_eq!(command_status(&[0x04, 0x0E, 3, 2, 0x05], READ_RSSI), None);
        // No adapter there, and the number that means all of them.
        assert!(platform::hang_up(0xFFFE, 19).is_err());
        assert_eq!(platform::hang_up(0xFFFF, 19).unwrap_err().raw_os_error(), Some(libc::ENODEV));
    }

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
        let f = platform::wanted_events();
        assert_eq!(f.type_mask, 1 << 4, "events only");
        assert_eq!(f.event_mask, [1 << 5, 1 << 30], "0x05, and 0x3E as bit 30 of the second word");
        assert!(platform::passes_le_meta(&f));
        // What a socket without CAP_NET_RAW gets back: LE Meta masked away.
        let masked = platform::HciFilter { event_mask: [0, 0], ..platform::wanted_events() };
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
