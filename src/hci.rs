//! What the Linux kernel knows about the Bluetooth adapter, below BlueZ.
//!
//! BlueZ can say a light is connected when it is not, and accept writes and
//! scans that go nowhere. The kernel's own numbers cannot be fooled that way:
//! packets and commands sent ([`counters`]), the connections it holds
//! ([`connections`], what `hcitool con` prints), and the advertising reports
//! the controller hands up ([`count_adverts`]). Reading them asks the
//! controller nothing, so it works on one that has stopped answering.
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
/// `heard` every configured light among them. Never returns.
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

/// Adapter `index`'s own Bluetooth address, most significant byte first.
pub fn adapter_address(index: u16) -> Option<[u8; 6]> {
    platform::adapter_address(index)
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
    last: Mutex<HashMap<[u8; 6], Instant>>,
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
        let sock = hci_socket(libc::SOCK_NONBLOCK)?;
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
                    let e = read_reports(&fd, adverts, heard).await;
                    adverts.listening.store(false, Ordering::Relaxed);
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
    async fn read_reports(fd: &AsyncFd<OwnedFd>, adverts: &Adverts, heard: &Heard) -> io::Error {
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
