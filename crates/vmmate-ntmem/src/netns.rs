// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! The environment's private network namespace (pro-tools gaps G2/G3).
//!
//! A VMMate environment has no IP at all: its sandbox profile allows Unix sockets inside the
//! environment's own wineserver directory and nothing else. Apps still talk to themselves over
//! TCP/UDP on 127.0.0.1 / ::1 (SMA Sunny Explorer's ODB service on 127.0.0.1:30100/32100, Mission
//! Planner's web server and MAVLink UDP listener, .NET Remoting). With `VMMATE_NETNS=1` the
//! wineserver creates every IPv4/IPv6 stream and datagram socket as an `AF_UNIX` socket of the
//! same type, and this module maps the Windows addresses onto names in
//! `<server dir>/lo/`:
//!
//! - `t4-<port>`, `t6-<port>`: TCP on IPv4 / IPv6, `u4-<port>`, `u6-<port>`: UDP.
//! - bind: the wildcard and every loopback address (127.0.0.0/8, ::1, ::ffff:127.x) name the
//!   same port; port 0 takes a free ephemeral port (49152-65535). A wildcard IPv6 bind also
//!   claims the IPv4 name (a symlink) when it is free, for dual-mode sockets.
//! - connect / sendto: loopback destinations only; anything else is unreachable (TCP) or
//!   dropped (UDP, as on a network with no peers).
//! - multicast: a datagram to a multicast group (224.0.0.0/4, ff00::/8) and
//!   port reaches every namespace socket bound to that port, the copy a host's loopback
//!   (IP_MULTICAST_LOOP, on by default) hands its local members. Datagram sockets with
//!   SO_REUSEADDR may share a port (WS-Discovery's 3702, SSDP's 1900): the first holds
//!   `u4-<port>`, the others `u4-<port>.1` .. `.9`; a unicast datagram reaches the first.
//! - the virtual adapter: vmmate-svchost's
//!   network view shows apps a non-loopback "Ethernet" adapter, 192.0.2.2/24 (TEST-NET-1,
//!   never routed) with a default route via 192.0.2.1 and the link-local fe80::76:6dff:fe6d:2.
//!   Its own addresses are this namespace's: bind and connect to them work like loopback (the
//!   same port names); every other address, the gateway included, stays unreachable, so no
//!   traffic ever leaves the environment. `VMMATE_VIRTUAL_ADAPTER=0` turns it off (and so
//!   does `VMMATE_NETNS=0`, which turns the namespace off).
//! - a datagram socket connected to a port nobody holds: Windows' UDP
//!   connect succeeds and every send succeeds (the datagrams are lost, as to a closed port).
//!   An AF_UNIX connect to a missing name fails, so the wineserver connects the socket to the
//!   namespace's sink `lo/u-sink` instead (its peer address stays the port asked for); a thread
//!   of the wineserver reads and discards what arrives there.
//!   Group membership is not tracked (joins are accepted as before), so a socket bound to the
//!   port receives the group's datagrams without joining. A UDP connect to a group stays
//!   unreachable; a dual-mode `[::]` socket on a shared name gets no IPv4 alias, so only the
//!   first holder of a port is reached by both families.
//! - the names read back (getsockname, getpeername, accept, recvfrom) become 127.0.0.1:port or
//!   [::1]:port again.
//!
//! The kernel does the rest (queues, poll readiness, back-pressure): no relay process, no
//! copy, nothing running at rest. Two environments never see each other: each has its own
//! server directory and its sandbox allows Unix sockets only below its own. The host's
//! loopback services stay unreachable, because nothing in the environment uses IP.
//!
//! G3: the machine's own name (`gethostname`, without `.local`, its first label, Wine's
//! 15-character computer name) and `localhost` resolve to the environment's interface
//! list, which is loopback only (vmmate-svchost's NSI view), without DNS or mDNS.
//!
//! No allocation, no std. Every entry point is called from C (wineserver `server/sock.c`,
//! ntdll `unix/socket.c`, ws2_32 `unixlib.c`; engine patches 0034/0035).

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};

pub const WS_AF_INET: u16 = 2;
pub const WS_AF_INET6: u16 = 23;
pub const WS_SOCKADDR_IN: usize = 16;
pub const WS_SOCKADDR_IN6: usize = 28;
/// Longest server directory accepted (`sun_path` is 104 bytes; the name adds "/lo/t6-65535").
pub const DIR_MAX: usize = 88;
const EPHEMERAL_FIRST: u32 = 49152;
const EPHEMERAL_COUNT: u32 = 65536 - EPHEMERAL_FIRST;

/// What a Windows socket address names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Any,
    Loopback,
    Multicast,
    Other,
}

/// Extra names a shared (SO_REUSEADDR) datagram port can have besides its first.
pub const SHARE_MAX: u8 = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Addr {
    pub v6: bool,
    pub port: u16,
    pub kind: Kind,
}

/// The virtual adapter's IPv4 address (vmmate-svchost nsi.rs `VIRTUAL_V4` holds the same).
pub const VIRTUAL_V4: [u8; 4] = [192, 0, 2, 2];
/// Its interface index (vmmate-svchost nsi.rs: loopback 1, the virtual adapter 2), the scope id
/// of its link-local address.
pub const VIRTUAL_IF_INDEX: u32 = 2;
/// Its IPv6 link-local address, fe80::76:6dff:fe6d:2 (EUI-64 of 02:76:6d:6d:00:02).
pub const VIRTUAL_V6: [u8; 16] = [
    0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0x00, 0x76, 0x6d, 0xff, 0xfe, 0x6d, 0x00, 0x02,
];

/// Whether the virtual adapter's addresses are local (set once at init from the
/// environment; tests set it directly).
static VIRTUAL: AtomicU8 = AtomicU8::new(0);

fn virtual_on() -> bool {
    VIRTUAL.load(Ordering::Relaxed) != 0
}

fn v4_kind(ip: &[u8]) -> Kind {
    if ip == [0, 0, 0, 0] {
        Kind::Any
    } else if ip[0] == 127 || (virtual_on() && ip == VIRTUAL_V4) {
        Kind::Loopback
    } else if ip[0] & 0xf0 == 0xe0
        || ip == [255, 255, 255, 255]
        || (virtual_on() && ip == [192, 0, 2, 255])
    {
        // a group, or a broadcast (limited, or the adapter subnet's): like a network, the
        // namespace delivers it to every socket of the port (dplayx's session
        // enumeration broadcasts to 255.255.255.255:47624)
        Kind::Multicast
    } else {
        Kind::Other
    }
}

/// Whether an IPv6 address's scope id (little-endian bytes) names an interface that has it: 0 (the
/// default), the wildcard's any, ::1's loopback (1), the virtual adapter's link-local address its
/// interface (2). Windows refuses a bind with another one (WSAEADDRNOTAVAIL, ws2_32:sock
/// test_bind).
fn scope_fits(addr: &[u8], scope: &[u8]) -> bool {
    let scope = u32::from_le_bytes([scope[0], scope[1], scope[2], scope[3]]);
    if scope == 0 || addr.iter().all(|&b| b == 0) {
        return true;
    }
    if addr[..15].iter().all(|&b| b == 0) && addr[15] == 1 {
        return scope == 1;
    }
    if virtual_on() && addr == VIRTUAL_V6 {
        return scope == VIRTUAL_IF_INDEX;
    }
    true
}

/// Parse a Windows `SOCKADDR_IN` / `SOCKADDR_IN6`.
pub fn parse_ws(ws: &[u8]) -> Option<Addr> {
    let family = u16::from_le_bytes([*ws.first()?, *ws.get(1)?]);
    let port = u16::from_be_bytes([*ws.get(2)?, *ws.get(3)?]);
    match family {
        WS_AF_INET if ws.len() >= WS_SOCKADDR_IN => Some(Addr {
            v6: false,
            port,
            kind: v4_kind(&ws[4..8]),
        }),
        WS_AF_INET6 if ws.len() >= WS_SOCKADDR_IN6 => {
            let a = &ws[8..24];
            let kind = if a.iter().all(|&b| b == 0) {
                Kind::Any
            } else if (a[..15].iter().all(|&b| b == 0) && a[15] == 1)
                || (virtual_on() && a == VIRTUAL_V6)
            {
                Kind::Loopback
            } else if a[0] == 0xff {
                Kind::Multicast
            } else if a[..10].iter().all(|&b| b == 0) && a[10] == 0xff && a[11] == 0xff {
                // v4-mapped: only a mapped loopback is ours (::ffff:0.0.0.0 is not a wildcard).
                match v4_kind(&a[12..16]) {
                    Kind::Loopback => Kind::Loopback,
                    _ => Kind::Other,
                }
            } else {
                Kind::Other
            };
            Some(Addr {
                v6: true,
                port,
                kind,
            })
        }
        _ => None,
    }
}

/// Write the loopback address of the family with `port`; returns the length (0: no room).
pub fn write_ws(v6: bool, port: u16, out: &mut [u8]) -> usize {
    let need = if v6 { WS_SOCKADDR_IN6 } else { WS_SOCKADDR_IN };
    if out.len() < need {
        return 0;
    }
    out[..need].fill(0);
    let family = if v6 { WS_AF_INET6 } else { WS_AF_INET };
    out[0..2].copy_from_slice(&family.to_le_bytes());
    out[2..4].copy_from_slice(&port.to_be_bytes());
    if v6 {
        out[23] = 1;
    } else {
        out[4..8].copy_from_slice(&[127, 0, 0, 1]);
    }
    need
}

/// The name of a port in the namespace: `t4-30100`. Returns the buffer and its length.
pub fn name(dgram: bool, v6: bool, port: u16) -> ([u8; 11], usize) {
    name_slot(dgram, v6, port, 0)
}

/// The name of a port's `slot`th shared name (0: the port's own): `u4-3702.2`.
pub fn name_slot(dgram: bool, v6: bool, port: u16, slot: u8) -> ([u8; 11], usize) {
    let mut b = [0u8; 11];
    b[0] = if dgram { b'u' } else { b't' };
    b[1] = if v6 { b'6' } else { b'4' };
    b[2] = b'-';
    let mut digits = [0u8; 5];
    let mut n = port;
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let d = &digits[i..];
    b[3..3 + d.len()].copy_from_slice(d);
    let mut n = 3 + d.len();
    if slot != 0 {
        b[n] = b'.';
        b[n + 1] = b'0' + slot.min(SHARE_MAX);
        n += 2;
    }
    (b, n)
}

/// Inverse of [`name`]: (dgram, v6, port). Strict: no leading zeros, port 1-65535.
pub fn parse_name(s: &[u8]) -> Option<(bool, bool, u16)> {
    parse_name_slot(s).map(|(d, v6, p, _)| (d, v6, p))
}

/// Inverse of [`name_slot`]: (dgram, v6, port, slot). Shared names exist for datagrams only.
pub fn parse_name_slot(s: &[u8]) -> Option<(bool, bool, u16, u8)> {
    let (s, slot) = match s.len().checked_sub(2).map(|i| (&s[..i], &s[i..])) {
        Some((base, [b'.', d])) if (b'1'..=b'0' + SHARE_MAX).contains(d) && s[0] == b'u' => {
            (base, d - b'0')
        }
        _ => (s, 0),
    };
    if s.len() < 4 || s.len() > 8 || s[2] != b'-' {
        return None;
    }
    let dgram = match s[0] {
        b't' => false,
        b'u' => true,
        _ => return None,
    };
    let v6 = match s[1] {
        b'4' => false,
        b'6' => true,
        _ => return None,
    };
    let digits = &s[3..];
    if digits[0] == b'0' {
        return None;
    }
    let mut port: u32 = 0;
    for &c in digits {
        if !c.is_ascii_digit() {
            return None;
        }
        port = port * 10 + u32::from(c - b'0');
    }
    if port == 0 || port > 65535 {
        return None;
    }
    Some((dgram, v6, port as u16, slot))
}

fn eq_ci(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// Whether `name` is the machine's own name for `hostname` (G3): `localhost`, the host name,
/// the host name without `.local`, its first label, or Wine's computer name (the first label
/// cut to 15 characters). A trailing dot is ignored.
pub fn own_name(name: &[u8], hostname: &[u8]) -> bool {
    let name = name.strip_suffix(b".").unwrap_or(name);
    if name.is_empty() {
        return false;
    }
    if eq_ci(name, b"localhost") || eq_ci(name, b"localhost.localdomain") {
        return true;
    }
    let host = hostname.strip_suffix(b".").unwrap_or(hostname);
    if host.is_empty() {
        return false;
    }
    let label = host.split(|&c| c == b'.').next().unwrap_or(host);
    let computer = &label[..label.len().min(15)];
    let mut local = [0u8; 270];
    let with_local = label.len() + 6 <= local.len() && {
        local[..label.len()].copy_from_slice(label);
        local[label.len()..label.len() + 6].copy_from_slice(b".local");
        eq_ci(name, &local[..label.len() + 6])
    };
    eq_ci(name, host)
        || eq_ci(name, label)
        || eq_ci(name, computer)
        || host.strip_suffix(b".local").is_some_and(|h| eq_ci(name, h))
        || with_local
}

/// A namespace rooted at `<dir>` (the `lo` directory itself).
pub struct Ns {
    dir: [u8; DIR_MAX + 4],
    len: usize,
}

impl Ns {
    /// `server_dir` + "/lo". None if too long.
    pub fn new(server_dir: &[u8]) -> Option<Ns> {
        let server_dir = server_dir.strip_suffix(b"/").unwrap_or(server_dir);
        if server_dir.is_empty() || server_dir.len() > DIR_MAX || server_dir.contains(&0) {
            return None;
        }
        let mut dir = [0u8; DIR_MAX + 4];
        dir[..server_dir.len()].copy_from_slice(server_dir);
        dir[server_dir.len()..server_dir.len() + 3].copy_from_slice(b"/lo");
        Some(Ns {
            dir,
            len: server_dir.len() + 3,
        })
    }

    pub fn dir(&self) -> &[u8] {
        &self.dir[..self.len]
    }

    /// `sockaddr_un` for a name; returns its length (`SUN_LEN`).
    pub fn sun(&self, dgram: bool, v6: bool, port: u16, out: &mut libc::sockaddr_un) -> u32 {
        // SAFETY: sockaddr_un is plain data; all-zero is valid.
        *out = unsafe { core::mem::zeroed() };
        let mut p = [0u8; 110];
        let i = self.fill(dgram, v6, port, &mut p);
        for (d, &c) in out.sun_path.iter_mut().zip(&p[..i]) {
            *d = c as libc::c_char;
        }
        let len = (2 + i) as u32;
        crate::host::set_sun_len(out, len as u8);
        out.sun_family = libc::AF_UNIX as libc::sa_family_t;
        len
    }

    /// Read a namespace `sockaddr_un` back: Some(None) = unnamed, Some(Some(..)) = ours.
    pub fn parse_sun(&self, sun: &[u8]) -> Option<Option<(bool, bool, u16)>> {
        self.parse_sun_slot(sun)
            .map(|o| o.map(|(d, v6, p, _)| (d, v6, p)))
    }

    /// [`Ns::parse_sun`] with the shared-name slot.
    pub fn parse_sun_slot(&self, sun: &[u8]) -> Option<Option<(bool, bool, u16, u8)>> {
        if sun.len() < 2 || !crate::host::sun_is_unix(sun) {
            return None;
        }
        let path = &sun[2..];
        let path = &path[..path.iter().position(|&c| c == 0).unwrap_or(path.len())];
        if path.is_empty() {
            return Some(None);
        }
        let rest = path.strip_prefix(self.dir())?.strip_prefix(b"/")?;
        parse_name_slot(rest).map(Some)
    }

    /// `sockaddr_un` for a port's `slot`th name; returns its length.
    fn sun_slot(
        &self,
        dgram: bool,
        v6: bool,
        port: u16,
        slot: u8,
        out: &mut libc::sockaddr_un,
    ) -> u32 {
        // SAFETY: sockaddr_un is plain data; all-zero is valid.
        *out = unsafe { core::mem::zeroed() };
        let mut p = [0u8; 110];
        let i = self.fill_slot(dgram, v6, port, slot, &mut p);
        for (d, &c) in out.sun_path.iter_mut().zip(&p[..i]) {
            *d = c as libc::c_char;
        }
        let len = (2 + i) as u32;
        crate::host::set_sun_len(out, len as u8);
        out.sun_family = libc::AF_UNIX as libc::sa_family_t;
        len
    }

    /// `<dir>/<name>` into `out`; returns its length (`out` stays NUL-terminated).
    fn fill(&self, dgram: bool, v6: bool, port: u16, out: &mut [u8; 110]) -> usize {
        self.fill_slot(dgram, v6, port, 0, out)
    }

    fn fill_slot(&self, dgram: bool, v6: bool, port: u16, slot: u8, out: &mut [u8; 110]) -> usize {
        out.fill(0);
        let (n, nlen) = name_slot(dgram, v6, port, slot);
        let d = self.dir();
        out[..d.len()].copy_from_slice(d);
        out[d.len()] = b'/';
        out[d.len() + 1..d.len() + 1 + nlen].copy_from_slice(&n[..nlen]);
        d.len() + 1 + nlen
    }

    fn path(&self, dgram: bool, v6: bool, port: u16, out: &mut [u8; 110]) -> *const libc::c_char {
        self.fill(dgram, v6, port, out);
        out.as_ptr().cast()
    }

    /// [`Ns::sink_path`] for netegress.rs.
    pub(crate) fn sink_path_pub(&self, out: &mut [u8; 110]) -> usize {
        self.sink_path(out)
    }

    /// `<dir>/u-sink`, NUL-terminated, in `out`; returns the length without the NUL.
    fn sink_path(&self, out: &mut [u8; 110]) -> usize {
        out.fill(0);
        let d = self.dir();
        out[..d.len()].copy_from_slice(d);
        out[d.len()..d.len() + 7].copy_from_slice(b"/u-sink");
        d.len() + 7
    }

    /// The wineserver's datagram sink: bind `lo/u-sink` and drain it on a thread of its own
    /// (all signals blocked there, so the server's handlers keep running on its main thread).
    /// Returns false if it could not be set up (connects to unbound ports then stay refused).
    pub fn start_sink(&self) -> bool {
        let mut p = [0u8; 110];
        let n = self.sink_path(&mut p);
        // SAFETY: plain syscalls on our own NUL-terminated path and descriptor.
        unsafe {
            libc::unlink(p.as_ptr().cast());
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0);
            if fd < 0 {
                return false;
            }
            let mut sun: libc::sockaddr_un = core::mem::zeroed();
            for (d, &c) in sun.sun_path.iter_mut().zip(&p[..n]) {
                *d = c as libc::c_char;
            }
            crate::host::set_sun_len(&mut sun, (2 + n) as u8);
            sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let one: i32 = 1 << 20;
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const one).cast(),
                4,
            );
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            if libc::bind(fd, (&raw const sun).cast(), (2 + n) as u32) != 0 {
                libc::close(fd);
                return false;
            }
            let mut all: libc::sigset_t = core::mem::zeroed();
            let mut old: libc::sigset_t = core::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
            let mut t: libc::pthread_t = 0;
            let ok = libc::pthread_create(
                &mut t,
                core::ptr::null(),
                sink_thread,
                fd as usize as *mut libc::c_void,
            ) == 0;
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, core::ptr::null_mut());
            if !ok {
                libc::close(fd);
                libc::unlink(p.as_ptr().cast());
                return false;
            }
            libc::pthread_detach(t);
        }
        true
    }

    /// Connect a namespace datagram socket to the sink (a connect to a port nobody holds).
    /// Ok or Err(errno).
    pub fn sink_connect(&self, fd: i32) -> Result<(), i32> {
        let mut p = [0u8; 110];
        let n = self.sink_path(&mut p);
        // SAFETY: a valid sockaddr_un built from our own path.
        unsafe {
            let mut sun: libc::sockaddr_un = core::mem::zeroed();
            for (d, &c) in sun.sun_path.iter_mut().zip(&p[..n]) {
                *d = c as libc::c_char;
            }
            crate::host::set_sun_len(&mut sun, (2 + n) as u8);
            sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
            if libc::connect(fd, (&raw const sun).cast(), (2 + n) as u32) == 0 {
                Ok(())
            } else {
                Err(crate::host::errno())
            }
        }
    }

    /// Create the directory (0700) and, for the wineserver, drop names a previous server left:
    /// only the wineserver binds, and a new one starts with no sockets.
    pub fn prepare(&self, clean: bool) {
        let mut d = [0u8; DIR_MAX + 5];
        d[..self.len].copy_from_slice(self.dir());
        // SAFETY: d is NUL-terminated.
        unsafe {
            libc::mkdir(d.as_ptr().cast(), 0o700);
        }
        if !clean {
            return;
        }
        // SAFETY: opendir/readdir/unlinkat on our own directory; entries are copied before use.
        unsafe {
            let dir = libc::opendir(d.as_ptr().cast());
            if dir.is_null() {
                return;
            }
            let dfd = libc::dirfd(dir);
            loop {
                let e = libc::readdir(dir);
                if e.is_null() {
                    break;
                }
                let nm = &(*e).d_name;
                let n = nm.iter().position(|&c| c == 0).unwrap_or(nm.len());
                let bytes = core::slice::from_raw_parts(nm.as_ptr().cast::<u8>(), n);
                if parse_name(bytes).is_some() {
                    libc::unlinkat(dfd, nm.as_ptr(), 0);
                }
            }
            libc::closedir(dir);
        }
    }

    /// Bind `fd` (an AF_UNIX socket) for the Windows address. Ok(port) or Err(errno).
    /// `reuse` (SO_REUSEADDR): a datagram socket may share a port that is taken.
    pub fn bind(&self, fd: i32, a: Addr, dgram: bool, reuse: bool) -> Result<u16, i32> {
        self.bind_v6only(fd, a, dgram, reuse, false)
    }

    /// [`Self::bind`]; `v6only` (IPV6_V6ONLY, Windows' default for IPv6 sockets): a wildcard IPv6
    /// bind takes no IPv4 alias name, so IPv4 peers do not reach it.
    pub fn bind_v6only(
        &self,
        fd: i32,
        a: Addr,
        dgram: bool,
        reuse: bool,
        v6only: bool,
    ) -> Result<u16, i32> {
        if matches!(a.kind, Kind::Other | Kind::Multicast) {
            return Err(libc::EADDRNOTAVAIL);
        }
        if a.port != 0 {
            // Without SO_REUSEADDR a port its sharers still hold is taken, as on Windows.
            if dgram && !reuse && self.shared_slot(a.v6, a.port).is_some() {
                return Err(libc::EADDRINUSE);
            }
            let r = self.bind_port(fd, a, dgram, a.port, v6only);
            if r != Err(libc::EADDRINUSE) || !dgram || !reuse {
                return r;
            }
            for slot in 1..=SHARE_MAX {
                // SAFETY: sockaddr_un is plain C data; all-zero is a valid value.
                let mut sun: libc::sockaddr_un = unsafe { core::mem::zeroed() };
                let len = self.sun_slot(dgram, a.v6, a.port, slot, &mut sun);
                // SAFETY: a valid sockaddr_un of `len` bytes.
                if unsafe { libc::bind(fd, (&raw const sun).cast(), len) } == 0 {
                    return Ok(a.port);
                }
                match crate::host::errno() {
                    libc::EADDRINUSE | libc::EEXIST => continue,
                    e => return Err(e),
                }
            }
            return Err(libc::EADDRINUSE);
        }
        let start = next_ephemeral();
        for i in 0..EPHEMERAL_COUNT {
            let port = (EPHEMERAL_FIRST + (start + i) % EPHEMERAL_COUNT) as u16;
            if self.exists(dgram, a.v6, port) {
                continue;
            }
            match self.bind_port(fd, a, dgram, port, v6only) {
                Err(libc::EADDRINUSE) => continue,
                r => return r,
            }
        }
        Err(libc::EADDRINUSE)
    }

    /// Whether the port is taken: its own name or, for datagrams, a shared one (the first
    /// holder may have closed while sharers remain).
    fn exists(&self, dgram: bool, v6: bool, port: u16) -> bool {
        self.exists_slot(dgram, v6, port, 0) || (dgram && self.shared_slot(v6, port).is_some())
    }

    fn exists_slot(&self, dgram: bool, v6: bool, port: u16, slot: u8) -> bool {
        let mut p = [0u8; 110];
        self.fill_slot(dgram, v6, port, slot, &mut p);
        // SAFETY: p is NUL-terminated; st is written by lstat.
        unsafe {
            let mut st: libc::stat = core::mem::zeroed();
            libc::lstat(p.as_ptr().cast(), &mut st) == 0
        }
    }

    /// The first shared datagram name of a port that exists.
    fn shared_slot(&self, v6: bool, port: u16) -> Option<u8> {
        (1..=SHARE_MAX).find(|&s| self.exists_slot(true, v6, port, s))
    }

    fn bind_port(
        &self,
        fd: i32,
        a: Addr,
        dgram: bool,
        port: u16,
        v6only: bool,
    ) -> Result<u16, i32> {
        let mut p = [0u8; 110];
        let path = self.path(dgram, a.v6, port, &mut p);
        // SAFETY: plain syscalls on NUL-terminated paths and a valid sockaddr_un.
        unsafe {
            let mut st: libc::stat = core::mem::zeroed();
            // An IPv4 name held only as a dual-mode alias yields to a real IPv4 bind.
            if !a.v6
                && libc::lstat(path, &mut st) == 0
                && st.st_mode & libc::S_IFMT == libc::S_IFLNK
            {
                libc::unlink(path);
            }
            let mut sun: libc::sockaddr_un = core::mem::zeroed();
            let len = self.sun(dgram, a.v6, port, &mut sun);
            if libc::bind(fd, (&raw const sun).cast(), len) != 0 {
                let e = crate::host::errno();
                return Err(if e == libc::EEXIST {
                    libc::EADDRINUSE
                } else {
                    e
                });
            }
            if a.v6 && a.kind == Kind::Any && !v6only {
                let mut q = [0u8; 110];
                let alias = self.path(dgram, false, port, &mut q);
                let (n, nlen) = name(dgram, true, port);
                let mut target = [0u8; 10];
                target[..nlen].copy_from_slice(&n[..nlen]);
                libc::symlink(target.as_ptr().cast(), alias); // best effort
            }
        }
        Ok(port)
    }

    /// Remove the names `fd` holds (only call for sockets this namespace bound).
    pub fn unbind(&self, fd: i32) {
        // SAFETY: getsockname into a sockaddr_un-sized buffer; paths are NUL-terminated.
        unsafe {
            let mut sun: libc::sockaddr_un = core::mem::zeroed();
            let mut len = core::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            if libc::getsockname(fd, (&raw mut sun).cast(), &mut len) != 0 {
                return;
            }
            let bytes = core::slice::from_raw_parts(
                (&raw const sun).cast::<u8>(),
                (len as usize).min(core::mem::size_of::<libc::sockaddr_un>()),
            );
            let Some(Some((dgram, v6, port, slot))) = self.parse_sun_slot(bytes) else {
                return;
            };
            let mut p = [0u8; 110];
            self.fill_slot(dgram, v6, port, slot, &mut p);
            libc::unlink(p.as_ptr().cast());
            if v6 && slot == 0 {
                let mut q = [0u8; 110];
                let alias = self.path(dgram, false, port, &mut q);
                let mut t = [0u8; 16];
                let n = libc::readlink(alias, t.as_mut_ptr().cast(), t.len());
                let (want, wlen) = name(dgram, true, port);
                if n == wlen as isize && t[..wlen] == want[..wlen] {
                    libc::unlink(alias);
                }
            }
        }
    }

    /// The namespace name of a destination: Ok(len of `out`), Err(errno) when it is outside
    /// the namespace (ENETUNREACH) or not an address (EAFNOSUPPORT / EADDRNOTAVAIL).
    /// `send`: the destination of a datagram send (sendto), which may be a multicast group;
    /// a connect never names a group (ENETUNREACH, as before multicast existed here).
    pub fn dest(
        &self,
        ws: &[u8],
        dgram: bool,
        send: bool,
        out: &mut libc::sockaddr_un,
    ) -> Result<u32, i32> {
        let a = parse_ws(ws).ok_or(libc::EAFNOSUPPORT)?;
        match a.kind {
            Kind::Loopback if a.port != 0 => Ok(self.sun(dgram, a.v6, a.port, out)),
            Kind::Multicast if dgram && send && a.port != 0 => {
                Ok(self.sun(dgram, a.v6, a.port, out))
            }
            Kind::Loopback | Kind::Any => Err(libc::EADDRNOTAVAIL),
            Kind::Multicast | Kind::Other => Err(libc::ENETUNREACH),
        }
    }

    /// A datagram `msg` to the multicast destination `ws` also goes to the port's shared
    /// names (the caller sends to its first name, [`Ns::dest`]). A unicast one the port's
    /// first name did not take (`delivered` false: its first holder closed while sharers
    /// remain) goes to the first shared name; a delivered unicast costs nothing here. Copies
    /// that do not fit a full receive queue are dropped, as on a network. Returns how many
    /// were sent.
    pub fn fanout(&self, fd: i32, msg: &libc::msghdr, ws: &[u8], delivered: bool) -> u32 {
        let Some(a) = parse_ws(ws) else {
            return 0;
        };
        if a.port == 0 {
            return 0;
        }
        let slots = match a.kind {
            Kind::Multicast => 1..=SHARE_MAX,
            Kind::Loopback if !delivered => match self.shared_slot(a.v6, a.port) {
                Some(s) => s..=s,
                None => return 0,
            },
            _ => return 0,
        };
        let mut sent = 0;
        for slot in slots {
            // SAFETY: sockaddr_un is plain C data; all-zero is a valid value.
            let mut sun: libc::sockaddr_un = unsafe { core::mem::zeroed() };
            let len = self.sun_slot(true, a.v6, a.port, slot, &mut sun);
            let mut m = *msg;
            m.msg_name = (&raw mut sun).cast();
            m.msg_namelen = len;
            // SAFETY: `m` is the caller's msghdr with our own name; MSG_DONTWAIT: never block.
            if unsafe { libc::sendmsg(fd, &m, libc::MSG_DONTWAIT) } >= 0 {
                sent += 1;
            }
        }
        sent
    }
}

/// The sink's drain loop: datagrams are read into a small buffer and dropped (a datagram
/// longer than the buffer is truncated and discarded by recv).
extern "C" fn sink_thread(arg: *mut libc::c_void) -> *mut libc::c_void {
    let fd = arg as usize as i32;
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: recv into our own buffer on our own descriptor.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 && crate::host::errno() != libc::EINTR {
            // the descriptor is gone (never closed by the server: it lives as long as it)
            return core::ptr::null_mut();
        }
    }
}

static EPHEMERAL: AtomicU32 = AtomicU32::new(u32::MAX);

fn next_ephemeral() -> u32 {
    let mut cur = EPHEMERAL.load(Ordering::Relaxed);
    if cur == u32::MAX {
        // SAFETY: getpid has no preconditions.
        cur = (unsafe { libc::getpid() } as u32).wrapping_mul(2_654_435_761) % EPHEMERAL_COUNT;
    }
    EPHEMERAL.store((cur + 1) % EPHEMERAL_COUNT, Ordering::Relaxed);
    cur
}

// The process-wide namespace, set once by vmm_netns_init.
struct Global(UnsafeCell<Option<Ns>>);
// SAFETY: written once while STATE is 1 (single writer), read only after STATE is 2.
unsafe impl Sync for Global {}
static NS: Global = Global(UnsafeCell::new(None));
static STATE: AtomicU8 = AtomicU8::new(0); // 0 unset, 1 writing, 2 ready, 3 off

/// The process's namespace, if on (netegress.rs).
pub(crate) fn global_ns() -> Option<&'static Ns> {
    global()
}

fn global() -> Option<&'static Ns> {
    if STATE.load(Ordering::Acquire) != 2 {
        return None;
    }
    // SAFETY: STATE 2 means NS was written and is never written again.
    unsafe { (*NS.0.get()).as_ref() }
}

fn env_on() -> bool {
    // SAFETY: getenv with a NUL-terminated name; the result is read before returning.
    unsafe {
        let v = libc::getenv(c"VMMATE_NETNS".as_ptr());
        !v.is_null() && *v == b'1' as libc::c_char && *v.add(1) == 0
    }
}

/// VMMATE_VIRTUAL_ADAPTER: on unless "0".
fn virtual_env_on() -> bool {
    // SAFETY: getenv with a NUL-terminated name; the result is read before returning.
    unsafe {
        let v = libc::getenv(c"VMMATE_VIRTUAL_ADAPTER".as_ptr());
        v.is_null() || !(*v == b'0' as libc::c_char && *v.add(1) == 0)
    }
}

unsafe fn cstr<'a>(p: *const libc::c_char) -> &'a [u8] {
    // SAFETY: caller passes a NUL-terminated string.
    unsafe { core::slice::from_raw_parts(p.cast::<u8>(), libc::strlen(p)) }
}

/// Turn the namespace on for this process if `VMMATE_NETNS=1`: `server_dir` is Wine's
/// server directory; the wineserver (`is_server` 1) creates `lo/` and clears it. Returns 1 if
/// on.
///
/// # Safety
/// `server_dir` is NULL or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_init(server_dir: *const libc::c_char, is_server: i32) -> i32 {
    if server_dir.is_null() || !env_on() {
        let _ = STATE.compare_exchange(0, 3, Ordering::AcqRel, Ordering::Acquire);
        return 0;
    }
    if STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return i32::from(global().is_some());
    }
    VIRTUAL.store(u8::from(virtual_env_on()), Ordering::Relaxed);
    // SAFETY: caller contract.
    let ns = Ns::new(unsafe { cstr(server_dir) });
    if let Some(ns) = &ns {
        ns.prepare(is_server != 0);
        if is_server != 0 {
            ns.start_sink();
        }
    }
    let on = ns.is_some();
    if !on {
        // Loud, never silent (review of batch q): the controller refuses such a spawn first
        // (policy.rs NETNS_DIR_MAX), so this means a server directory it did not make.
        const MSG: &[u8] = b"vmmate: VMMATE_NETNS=1 but the network namespace cannot live in this \
server directory (empty or longer than 88 bytes): this process has none\n";
        // SAFETY: a static buffer written to stderr.
        unsafe { libc::write(2, MSG.as_ptr().cast(), MSG.len()) };
    }
    // SAFETY: STATE is 1: this is the only writer and nobody reads yet.
    unsafe { *NS.0.get() = ns };
    STATE.store(if on { 2 } else { 3 }, Ordering::Release);
    i32::from(on)
}

/// 1 if the namespace is on in this process.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_netns_enabled() -> i32 {
    i32::from(global().is_some())
}

/// Bind an AF_UNIX socket for a Windows address (`ws`, `ws_len` bytes); `*port` receives the
/// port (host order). Returns 0 or an errno value.
///
/// # Safety
/// `ws` is valid for `ws_len` bytes; `port` is NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_bind(
    fd: i32,
    ws: *const u8,
    ws_len: u32,
    dgram: i32,
    port: *mut u32,
) -> i32 {
    // dgram: bit 0 datagram, bit 1 SO_REUSEADDR (patch 0102), bit 2 IPV6_V6ONLY.
    let Some(ns) = global() else {
        return libc::EAFNOSUPPORT;
    };
    if ws.is_null() {
        return libc::EFAULT;
    }
    // SAFETY: caller contract.
    let bytes = unsafe { core::slice::from_raw_parts(ws, ws_len as usize) };
    let Some(a) = parse_ws(bytes) else {
        return libc::EAFNOSUPPORT;
    };
    if bytes.len() >= WS_SOCKADDR_IN6 && a.v6 && !scope_fits(&bytes[8..24], &bytes[24..28]) {
        return libc::EADDRNOTAVAIL;
    }
    match ns.bind_v6only(fd, a, dgram & 1 != 0, dgram & 2 != 0, dgram & 4 != 0) {
        Ok(p) => {
            if !port.is_null() {
                // SAFETY: caller contract.
                unsafe { *port = u32::from(p) };
            }
            0
        }
        Err(e) => e,
    }
}

/// Remove the namespace names a socket this process bound holds.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_netns_unbind(fd: i32) {
    if let Some(ns) = global() {
        ns.unbind(fd);
    }
}

/// The namespace `sockaddr_un` (written to `sun`, `sun_cap` bytes) for a destination. Returns
/// its length, or the negated errno: -ENETUNREACH outside the namespace, -EADDRNOTAVAIL for a
/// wildcard or port 0, -EAFNOSUPPORT for other families.
///
/// # Safety
/// `ws` is valid for `ws_len` bytes, `sun` for `sun_cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_dest(
    ws: *const u8,
    ws_len: u32,
    dgram: i32,
    sun: *mut u8,
    sun_cap: u32,
) -> i32 {
    let Some(ns) = global() else {
        return -libc::EAFNOSUPPORT;
    };
    if ws.is_null()
        || sun.is_null()
        || (sun_cap as usize) < core::mem::size_of::<libc::sockaddr_un>()
    {
        return -libc::EFAULT;
    }
    // SAFETY: caller contract; sockaddr_un has alignment 1.
    let (ws, out) = unsafe {
        (
            core::slice::from_raw_parts(ws, ws_len as usize),
            &mut *sun.cast::<libc::sockaddr_un>(),
        )
    };
    // dgram: bit 0 datagram, bit 1 a datagram send (multicast allowed; patch 0102).
    match ns.dest(ws, dgram & 1 != 0, dgram & 2 != 0, out) {
        Ok(len) => len as i32,
        Err(e) => -e,
    }
}

/// After sending `msg` on the namespace datagram socket `fd` to the Windows destination
/// `ws` (its first name, [`vmm_netns_dest`]; `delivered` 0 when that name was gone): send
/// copies to the port's shared names when `ws` is a multicast group, or a lost unicast to
/// the first shared name (patch 0102). Returns the number of copies.
///
/// # Safety
/// `msg` points to a valid `struct msghdr`; `ws` is valid for `ws_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_fanout(
    fd: i32,
    msg: *const libc::c_void,
    ws: *const u8,
    ws_len: u32,
    delivered: i32,
) -> i32 {
    let Some(ns) = global() else {
        return 0;
    };
    if msg.is_null() || ws.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let (msg, ws) = unsafe {
        (
            &*msg.cast::<libc::msghdr>(),
            core::slice::from_raw_parts(ws, ws_len as usize),
        )
    };
    ns.fanout(fd, msg, ws, delivered != 0) as i32
}

/// The virtual adapter's gateway, which the network view also names as its DNS server: in the
/// tables only, nothing answers there (vmmate-svchost nsi.rs `VIRTUAL_GATEWAY`).
pub const VIRTUAL_GATEWAY: [u8; 4] = [192, 0, 2, 1];

fn is_localhost(name: &[u8]) -> bool {
    let name = name.strip_suffix(b".").unwrap_or(name);
    eq_ci(name, b"localhost") || eq_ci(name, b"localhost.localdomain")
}

/// The IPv4 address the machine's own name `name` resolves to (G3): `localhost` is
/// 127.0.0.1; the host and computer names are the virtual adapter's 192.0.2.2 when it is shown,
/// else 127.0.0.1. Returns 1 and writes 4 bytes (network order) to `out`, or 0 when `name` is
/// not the machine's own (the caller asks the resolver). Without the namespace only the
/// environment's own name (VMMATE_HOSTNAME) is answered, as 127.0.0.1.
///
/// # Safety
/// `name` is NULL or a NUL-terminated string; `out` is valid for 4 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_own_v4(name: *const libc::c_char, out: *mut u8) -> i32 {
    if name.is_null() || out.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    if unsafe { vmm_netns_own_name(name) } == 0 {
        return 0;
    }
    // SAFETY: caller contract.
    let local = is_localhost(unsafe { cstr(name) });
    let a = if !local && vmm_netns_virtual_on() != 0 {
        VIRTUAL_V4
    } else {
        [127, 0, 0, 1]
    };
    // SAFETY: caller contract.
    unsafe { core::ptr::copy_nonoverlapping(a.as_ptr(), out, 4) };
    1
}

/// 1 if the namespace is on and shows the virtual adapter.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_netns_virtual_on() -> i32 {
    i32::from(global().is_some() && virtual_on())
}

/// The virtual adapter's interface index, its link-local address's scope id (vmmate-svchost
/// nsi.rs gives it index 2), or 0 when it is not shown.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_netns_virtual_index() -> u32 {
    if vmm_netns_virtual_on() != 0 {
        VIRTUAL_IF_INDEX
    } else {
        0
    }
}

/// The virtual adapter's IPv4 address (4 bytes, network order) into `out`: the local address of
/// a datagram socket connected through its default route. Returns 1, or 0 when it is not shown.
///
/// # Safety
/// `out` is NULL or valid for 4 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_virtual_v4(out: *mut u8) -> i32 {
    if out.is_null() || vmm_netns_virtual_on() == 0 {
        return 0;
    }
    // SAFETY: caller contract.
    unsafe { core::ptr::copy_nonoverlapping(VIRTUAL_V4.as_ptr(), out, 4) };
    1
}

/// 1 if the Windows address `ws` is an off-machine IPv4 unicast destination (plain or
/// v4-mapped) that the virtual adapter's default route would carry: not ours, not multicast,
/// not a broadcast (255.255.255.255 or the adapter subnet's 192.0.2.255), not 0.0.0.0. A UDP
/// connect to it goes to the namespace's sink. 0 otherwise or when the adapter is off.
///
/// # Safety
/// `ws` is NULL or valid for `ws_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_offlink_v4(ws: *const u8, ws_len: u32) -> i32 {
    if ws.is_null() || vmm_netns_virtual_on() == 0 {
        return 0;
    }
    // SAFETY: caller contract.
    let ws = unsafe { core::slice::from_raw_parts(ws, ws_len as usize) };
    i32::from(offlink_v4(ws))
}

fn offlink_v4(ws: &[u8]) -> bool {
    let Some(a) = parse_ws(ws) else {
        return false;
    };
    if a.kind != Kind::Other {
        return false;
    }
    let ip: [u8; 4] = if a.v6 {
        // v4-mapped only: the view has no IPv6 default route
        match ws.get(8..24) {
            Some(b) if b[..10].iter().all(|&x| x == 0) && b[10] == 0xff && b[11] == 0xff => {
                [b[12], b[13], b[14], b[15]]
            }
            _ => return false,
        }
    } else {
        [ws[4], ws[5], ws[6], ws[7]]
    };
    ip != [255, 255, 255, 255] && ip != [192, 0, 2, 255] && ip[0] & 0xf0 != 0xe0 && ip[0] != 0
}

/// One IPv4 interface of the environment's view (12 bytes, as engine/ntmem/vmmate_ntmem.h's
/// `struct vmm_if4`): address and mask in network order, Winsock IFF_* flags.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmmIf4 {
    pub addr: [u8; 4],
    pub mask: [u8; 4],
    pub flags: u32,
}

const WS_IFF_UP: u32 = 1;
const WS_IFF_BROADCAST: u32 = 2;
const WS_IFF_LOOPBACK: u32 = 4;
const WS_IFF_MULTICAST: u32 = 16;

/// The environment's IPv4 interfaces: loopback, and the virtual adapter when it is shown (the
/// same set vmmate-svchost's network view reports). Never the host's.
pub fn ifaces_v4() -> ([VmmIf4; 2], usize) {
    let lo = VmmIf4 {
        addr: [127, 0, 0, 1],
        mask: [255, 0, 0, 0],
        flags: WS_IFF_UP | WS_IFF_LOOPBACK | WS_IFF_MULTICAST,
    };
    let eth = VmmIf4 {
        addr: VIRTUAL_V4,
        mask: [255, 255, 255, 0],
        flags: WS_IFF_UP | WS_IFF_BROADCAST | WS_IFF_MULTICAST,
    };
    ([lo, eth], if virtual_on() { 2 } else { 1 })
}

/// The interface list a namespace process reports (SIO_GET_INTERFACE_LIST): writes up
/// to `cap` `struct vmm_if4` entries to `out` and returns how many there are, or -1 when the
/// namespace is off (the caller walks the host as before).
///
/// # Safety
/// `out` is NULL or valid for `cap` entries of 12 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_ifaces_v4(out: *mut libc::c_void, cap: u32) -> i32 {
    if global().is_none() {
        return -1;
    }
    let (list, n) = ifaces_v4();
    if !out.is_null() {
        let k = n.min(cap as usize);
        // SAFETY: caller contract; VmmIf4 is plain data.
        unsafe { core::ptr::copy_nonoverlapping(list.as_ptr(), out.cast::<VmmIf4>(), k) };
    }
    n as i32
}

/// The DNS servers a process of a namespace environment reports (GetNetworkParams,
/// GetAdaptersAddresses, DnsQueryConfig): never the host's resolvers (host configuration
/// stays hidden). -1: the namespace is off, ask the host as before; 0: none (no virtual
/// adapter); 1: one IPv4 server, the virtual adapter's gateway, written to `out` (4 bytes).
///
/// # Safety
/// `out` is NULL or valid for 4 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_dns_v4(out: *mut u8) -> i32 {
    if global().is_none() {
        return -1;
    }
    if !virtual_on() || out.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    unsafe { core::ptr::copy_nonoverlapping(VIRTUAL_GATEWAY.as_ptr(), out, 4) };
    1
}

/// 1 if the Windows address `ws` (`ws_len` bytes) is one of this machine's own, which the
/// namespace serves (loopback, the virtual adapter's addresses): the egress proxy (0038) must
/// not take a connect to it. 0 otherwise or when the namespace is off.
///
/// # Safety
/// `ws` is NULL or valid for `ws_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_is_local(ws: *const u8, ws_len: u32) -> i32 {
    if global().is_none() || ws.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let ws = unsafe { core::slice::from_raw_parts(ws, ws_len as usize) };
    i32::from(parse_ws(ws).is_some_and(|a| a.kind == Kind::Loopback))
}

/// Connect the namespace datagram socket `fd` to the wineserver's sink: what a UDP connect to
/// a port nobody holds does (patch lane 0002). Returns 0 or an errno value.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_netns_sink_connect(fd: i32) -> i32 {
    let Some(ns) = global() else {
        return libc::EAFNOSUPPORT;
    };
    match ns.sink_connect(fd) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Translate a namespace `sockaddr_un` (`sun_len` bytes) into the Windows address
/// (127.0.0.1 / ::1 and the port; an unnamed socket reads as 127.0.0.1:0). Returns the
/// Windows length (with `ws` NULL: the length needed), or -1 if it is not a namespace
/// address or `ws_cap` is too small.
///
/// # Safety
/// `sun` is valid for `sun_len` bytes; `ws` is NULL or valid for `ws_cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_from_unix(
    sun: *const u8,
    sun_len: u32,
    ws: *mut u8,
    ws_cap: u32,
) -> i32 {
    if sun.is_null() {
        return -1;
    }
    let len = (sun_len as usize).min(core::mem::size_of::<libc::sockaddr_un>());
    // SAFETY: caller contract.
    let sun = unsafe { core::slice::from_raw_parts(sun, len) };
    let parsed = match global() {
        Some(ns) => ns.parse_sun(sun),
        None => None,
    };
    let (v6, port) = match parsed {
        Some(Some((_, v6, port))) => (v6, port),
        Some(None) => (false, 0),
        None => return -1,
    };
    let need = if v6 { WS_SOCKADDR_IN6 } else { WS_SOCKADDR_IN };
    if ws.is_null() {
        return need as i32;
    }
    // SAFETY: caller contract.
    let out = unsafe { core::slice::from_raw_parts_mut(ws, ws_cap as usize) };
    match write_ws(v6, port, out) {
        0 => -1,
        n => n as i32,
    }
}

/// 1 if `fd` is a namespace socket (AF_UNIX, unnamed or named inside the namespace).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_netns_is_ns_fd(fd: i32) -> i32 {
    let Some(ns) = global() else {
        return 0;
    };
    // SAFETY: getsockname into a sockaddr_un-sized buffer.
    unsafe {
        let mut sun: libc::sockaddr_un = core::mem::zeroed();
        let mut len = core::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        if libc::getsockname(fd, (&raw mut sun).cast(), &mut len) != 0 {
            return 0;
        }
        let bytes = core::slice::from_raw_parts(
            (&raw const sun).cast::<u8>(),
            (len as usize).min(core::mem::size_of::<libc::sockaddr_un>()),
        );
        i32::from(ns.parse_sun(bytes).is_some())
    }
}

/// 1 if `name` is the machine's own name or `localhost` and `VMMATE_NETNS=1` (G3), or the
/// environment's own name (VMMATE_HOSTNAME) without the namespace: the
/// caller answers it from the environment's interfaces (loopback) instead of DNS.
///
/// # Safety
/// `name` is NULL or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_netns_own_name(name: *const libc::c_char) -> i32 {
    static ON: AtomicUsize = AtomicUsize::new(0); // 0 unknown, 1 off, 2 on
    if name.is_null() {
        return 0;
    }
    let on = match ON.load(Ordering::Relaxed) {
        0 => {
            let v = if env_on() { 2 } else { 1 };
            ON.store(v, Ordering::Relaxed);
            v
        }
        v => v,
    };
    let mut host = [0u8; 256];
    // The environment's own machine name (VMMATE_HOSTNAME, set by the controller: the Mac's
    // host name stays hidden), else the host's.
    // SAFETY: getenv with a NUL-terminated name; the value is copied before returning.
    let env_name = unsafe {
        let v = libc::getenv(c"VMMATE_HOSTNAME".as_ptr());
        if v.is_null() { &[][..] } else { cstr(v) }
    };
    if on != 2 {
        // Without the namespace (an A/B switch) the host's DNS cannot know the environment's
        // name, which gethostname still returns: it is answered as loopback (ws2_32:sock's
        // gethostbyname("") failed with 11001). Every other name, localhost included, goes
        // to the host as before.
        // SAFETY: caller contract.
        let n = unsafe { cstr(name) };
        return i32::from(!env_name.is_empty() && !is_localhost(n) && own_name(n, env_name));
    }
    let hlen = if !env_name.is_empty() && env_name.len() < host.len() {
        host[..env_name.len()].copy_from_slice(env_name);
        env_name.len()
    } else {
        // SAFETY: `host` is a live 256-byte buffer; gethostname writes at most len - 1 bytes, so the zeroed last byte keeps it NUL-terminated.
        unsafe {
            if libc::gethostname(host.as_mut_ptr().cast(), host.len() - 1) != 0 {
                0
            } else {
                host.iter().position(|&c| c == 0).unwrap_or(0)
            }
        }
    };
    // SAFETY: caller contract.
    i32::from(own_name(unsafe { cstr(name) }, &host[..hlen]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(ip: [u8; 4], port: u16) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..2].copy_from_slice(&WS_AF_INET.to_le_bytes());
        b[2..4].copy_from_slice(&port.to_be_bytes());
        b[4..8].copy_from_slice(&ip);
        b
    }

    fn v6(ip: [u8; 16], port: u16) -> [u8; 28] {
        let mut b = [0u8; 28];
        b[0..2].copy_from_slice(&WS_AF_INET6.to_le_bytes());
        b[2..4].copy_from_slice(&port.to_be_bytes());
        b[8..24].copy_from_slice(&ip);
        b
    }

    const LO6: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

    #[test]
    fn classifies_addresses() {
        let k = |b: &[u8]| parse_ws(b).unwrap().kind;
        assert_eq!(k(&v4([127, 0, 0, 1], 1)), Kind::Loopback);
        assert_eq!(k(&v4([127, 12, 34, 56], 1)), Kind::Loopback); // Wine's magic loopback
        assert_eq!(k(&v4([0, 0, 0, 0], 1)), Kind::Any);
        assert_eq!(k(&v4([192, 168, 1, 2], 1)), Kind::Other);
        assert_eq!(k(&v4([239, 255, 255, 250], 1)), Kind::Multicast);
        assert_eq!(k(&v4([224, 0, 0, 1], 1)), Kind::Multicast);
        assert_eq!(k(&v4([240, 0, 0, 1], 1)), Kind::Other);
        assert_eq!(k(&v4([255, 255, 255, 255], 47624)), Kind::Multicast);
        let mut ff02 = [0u8; 16];
        ff02[0] = 0xff;
        ff02[1] = 0x02;
        ff02[15] = 0x0c;
        assert_eq!(k(&v6(ff02, 1)), Kind::Multicast);
        assert_eq!(k(&v6(LO6, 1)), Kind::Loopback);
        assert_eq!(k(&v6([0; 16], 1)), Kind::Any);
        let mut m = [0u8; 16];
        m[10] = 0xff;
        m[11] = 0xff;
        m[12..].copy_from_slice(&[127, 0, 0, 1]);
        assert_eq!(k(&v6(m, 1)), Kind::Loopback);
        m[12..].copy_from_slice(&[0, 0, 0, 0]);
        assert_eq!(k(&v6(m, 1)), Kind::Other);
        assert_eq!(parse_ws(&v4([127, 0, 0, 1], 30100)).unwrap().port, 30100);
        assert!(parse_ws(&v4([127, 0, 0, 1], 1)[..15]).is_none());
        assert!(parse_ws(&[1, 0, 0, 0]).is_none()); // AF_UNIX
        assert!(parse_ws(&[]).is_none());
    }

    /// The virtual adapter's own addresses are local, its gateway and everything else are not.
    #[test]
    fn virtual_adapter_addresses() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                VIRTUAL.store(0, Ordering::Relaxed);
            }
        }
        let _reset = Reset;
        VIRTUAL.store(1, Ordering::Relaxed);
        let k = |b: &[u8]| parse_ws(b).unwrap().kind;
        assert_eq!(k(&v4(VIRTUAL_V4, 80)), Kind::Loopback);
        assert_eq!(k(&v4([192, 0, 2, 1], 80)), Kind::Other); // the gateway leads nowhere
        assert_eq!(k(&v4([192, 0, 2, 3], 80)), Kind::Other);
        assert_eq!(k(&v4([8, 8, 8, 8], 53)), Kind::Other);
        assert_eq!(k(&v6(VIRTUAL_V6, 80)), Kind::Loopback);
        let mut other = VIRTUAL_V6;
        other[15] = 1;
        assert_eq!(k(&v6(other, 80)), Kind::Other);
        assert!(offlink_v4(&v4([8, 8, 8, 8], 53)));
        assert!(offlink_v4(&v4([192, 0, 2, 1], 53))); // the gateway: off this machine
        assert!(!offlink_v4(&v4([255, 255, 255, 255], 53)));
        assert!(!offlink_v4(&v4([192, 0, 2, 255], 53)));
        assert!(!offlink_v4(&v4([239, 255, 255, 250], 1900)));
        assert!(!offlink_v4(&v4(VIRTUAL_V4, 53)));
        assert!(!offlink_v4(&v4([127, 0, 0, 1], 53)));
        // scope ids: 0 always, the address's own interface, nothing else
        let mut lo6 = [0u8; 16];
        lo6[15] = 1;
        assert!(scope_fits(&VIRTUAL_V6, &0u32.to_le_bytes()));
        assert!(scope_fits(&VIRTUAL_V6, &VIRTUAL_IF_INDEX.to_le_bytes()));
        assert!(!scope_fits(&VIRTUAL_V6, &0xabacabu32.to_le_bytes()));
        assert!(scope_fits(&lo6, &1u32.to_le_bytes()));
        assert!(!scope_fits(&lo6, &0xabacabu32.to_le_bytes()));
        assert!(scope_fits(&[0u8; 16], &7u32.to_le_bytes()));
        let mut m = [0u8; 16];
        m[10] = 0xff;
        m[11] = 0xff;
        m[12..].copy_from_slice(&[8, 8, 4, 4]);
        assert!(offlink_v4(&v6(m, 53)));
        let mut g = [0u8; 16];
        g[0] = 0x20;
        g[1] = 0x01;
        assert!(!offlink_v4(&v6(g, 53))); // global IPv6: no IPv6 default route
        let (l, n) = ifaces_v4();
        assert_eq!(n, 2);
        assert_eq!(l[1].addr, VIRTUAL_V4);
        assert_eq!(core::mem::size_of::<VmmIf4>(), 12);
        assert!(is_localhost(b"LocalHost."));
        assert!(!is_localhost(b"myhost"));
        VIRTUAL.store(0, Ordering::Relaxed);
        assert_eq!(k(&v4(VIRTUAL_V4, 80)), Kind::Other);
    }

    #[test]
    fn names_round_trip() {
        for (d, six, p) in [(false, false, 1), (true, true, 65535), (false, true, 30100)] {
            let (n, len) = name(d, six, p);
            assert_eq!(parse_name(&n[..len]), Some((d, six, p)));
        }
        assert_eq!(&name(false, false, 30100).0[..8], b"t4-30100");
        let (n, len) = name_slot(true, false, 3702, 3);
        assert_eq!(&n[..len], b"u4-3702.3");
        assert_eq!(parse_name_slot(&n[..len]), Some((true, false, 3702, 3)));
        assert_eq!(parse_name(&n[..len]), Some((true, false, 3702)));
        for bad in [
            &b"t4-3702.1"[..], // shared names are datagram-only
            b"u4-3702.0",
            b"u4-3702.a",
            b"u4-3702.",
        ] {
            assert_eq!(
                parse_name_slot(bad),
                None,
                "{:?}",
                core::str::from_utf8(bad)
            );
        }
        for bad in [
            &b"t4-0"[..],
            b"t4-65536",
            b"t4-030",
            b"x4-1",
            b"t5-1",
            b"t4_1",
            b"t4-",
            b"t4-1a",
        ] {
            assert_eq!(parse_name(bad), None, "{:?}", core::str::from_utf8(bad));
        }
    }

    #[test]
    fn writes_loopback() {
        let mut b = [0xaau8; 28];
        assert_eq!(write_ws(false, 80, &mut b), 16);
        assert_eq!(&b[..16], &v4([127, 0, 0, 1], 80));
        assert_eq!(write_ws(true, 80, &mut b), 28);
        assert_eq!(&b[..], &v6(LO6, 80));
        assert_eq!(write_ws(true, 80, &mut b[..27]), 0);
    }

    #[test]
    fn own_names() {
        let h = b"MacBook-Air.local";
        for n in [
            &b"MacBook-Air.local"[..],
            b"macbook-air.local",
            b"MACBOOK-AIR",
            b"MacBook-Air.local.",
            b"localhost",
            b"LocalHost",
        ] {
            assert!(own_name(n, h), "{:?}", core::str::from_utf8(n));
        }
        // Wine's computer name: first label, 15 characters.
        assert!(own_name(b"VERYLONGMACHINE", b"verylongmachinename.local"));
        assert!(own_name(
            b"verylongmachinename.local",
            b"verylongmachinename"
        ));
        for n in [
            &b"example.com"[..],
            b"",
            b".",
            b"MacBook",
            b"MacBook-Air.example",
        ] {
            assert!(!own_name(n, h), "{:?}", core::str::from_utf8(n));
        }
        assert!(!own_name(b"anything", b""));
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        // Short: sun_path is 104 bytes.
        let d = std::path::PathBuf::from(format!("/tmp/vmmns-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn ns_for(d: &std::path::Path) -> Ns {
        use std::os::unix::ffi::OsStrExt;
        let ns = Ns::new(d.as_os_str().as_bytes()).unwrap();
        ns.prepare(true);
        ns
    }

    fn sock(ty: i32) -> i32 {
        // SAFETY: socket(2) takes no pointers.
        let fd = unsafe { libc::socket(libc::AF_UNIX, ty, 0) };
        assert!(fd >= 0);
        fd
    }

    fn name_of(fd: i32, peer: bool) -> Vec<u8> {
        // SAFETY: sockaddr_un is plain C data; all-zero is a valid value.
        let mut sun: libc::sockaddr_un = unsafe { core::mem::zeroed() };
        let mut len = core::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        // SAFETY: `sun` is a live sockaddr_un and `len` holds its size, so the call writes at most that many bytes.
        let r = unsafe {
            if peer {
                libc::getpeername(fd, (&raw mut sun).cast(), &mut len)
            } else {
                libc::getsockname(fd, (&raw mut sun).cast(), &mut len)
            }
        };
        assert_eq!(r, 0);
        // SAFETY: the kernel set `len` to the bytes it filled, at most size_of::<sockaddr_un>() (the size passed in).
        unsafe { core::slice::from_raw_parts((&raw const sun).cast::<u8>(), len as usize) }.to_vec()
    }

    #[test]
    fn stream_listen_connect_accept_and_isolation() {
        let da = tmpdir("a");
        let db = tmpdir("b");
        let (a, b) = (ns_for(&da), ns_for(&db));
        assert!(da.join("lo").is_dir());

        // Server: bind 0.0.0.0:0 (ephemeral), listen.
        let srv = sock(libc::SOCK_STREAM);
        let any = parse_ws(&v4([0, 0, 0, 0], 0)).unwrap();
        let port = a.bind(srv, any, false, false).unwrap();
        assert!(port >= 49152);
        // SAFETY: listen(2) on a socket this test owns; no pointers.
        assert_eq!(unsafe { libc::listen(srv, 4) }, 0);
        assert_eq!(
            a.parse_sun(&name_of(srv, false)),
            Some(Some((false, false, port)))
        );
        // The same port again: in use.
        let other = sock(libc::SOCK_STREAM);
        let fixed = parse_ws(&v4([127, 0, 0, 1], port)).unwrap();
        assert_eq!(a.bind(other, fixed, false, false), Err(libc::EADDRINUSE));
        // A non-local address cannot be bound.
        let lan = parse_ws(&v4([10, 0, 0, 1], 0)).unwrap();
        assert_eq!(a.bind(other, lan, false, false), Err(libc::EADDRNOTAVAIL));

        // Client: auto-bound, connects to 127.0.0.1:port.
        let cli = sock(libc::SOCK_STREAM);
        let cport = a.bind(cli, any, false, false).unwrap();
        // SAFETY: sockaddr_un is plain C data; all-zero is a valid value.
        let mut sun: libc::sockaddr_un = unsafe { core::mem::zeroed() };
        let len = a
            .dest(&v4([127, 0, 0, 1], port), false, false, &mut sun)
            .unwrap();
        assert_eq!(
            // SAFETY: `sun` is a live sockaddr_un whose first `len` bytes `dest` filled.
            unsafe { libc::connect(cli, (&raw const sun).cast(), len) },
            0
        );
        // SAFETY: null address and length pointers are allowed by accept(2).
        let acc = unsafe { libc::accept(srv, core::ptr::null_mut(), core::ptr::null_mut()) };
        assert!(acc >= 0);
        // The accepted socket's peer reads back as the client's port.
        assert_eq!(
            a.parse_sun(&name_of(acc, true)),
            Some(Some((false, false, cport)))
        );
        assert_eq!(
            a.parse_sun(&name_of(acc, false)),
            Some(Some((false, false, port)))
        );
        // SAFETY: a 2-byte static buffer for a 2-byte write.
        assert_eq!(unsafe { libc::write(cli, b"hi".as_ptr().cast(), 2) }, 2);
        let mut buf = [0u8; 2];
        // SAFETY: `buf` is a live 2-byte array for a 2-byte read.
        assert_eq!(unsafe { libc::read(acc, buf.as_mut_ptr().cast(), 2) }, 2);
        assert_eq!(&buf, b"hi");

        // Destinations outside loopback are unreachable; the wildcard is not a destination.
        assert_eq!(
            a.dest(&v4([8, 8, 8, 8], 53), false, false, &mut sun),
            Err(libc::ENETUNREACH)
        );
        assert_eq!(
            a.dest(&v4([0, 0, 0, 0], 53), false, false, &mut sun),
            Err(libc::EADDRNOTAVAIL)
        );

        // Another environment's namespace does not have the port.
        let len = b
            .dest(&v4([127, 0, 0, 1], port), false, false, &mut sun)
            .unwrap();
        let x = sock(libc::SOCK_STREAM);
        assert_eq!(
            // SAFETY: `sun` is a live sockaddr_un whose first `len` bytes `dest` filled.
            unsafe { libc::connect(x, (&raw const sun).cast(), len) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOENT)
        );

        // Closing the listener's namespace entry: the name goes.
        a.unbind(srv);
        assert!(!a.exists(false, false, port));
        a.unbind(cli);
        assert!(!a.exists(false, false, cport));
        for fd in [srv, other, cli, acc, x] {
            // SAFETY: closes descriptors this test opened, each once.
            unsafe { libc::close(fd) };
        }
        // A new server clears stale names.
        std::fs::write(da.join("lo/t4-1234"), b"").unwrap();
        std::fs::write(da.join("lo/keep"), b"").unwrap();
        a.prepare(true);
        assert!(!da.join("lo/t4-1234").exists());
        assert!(da.join("lo/keep").exists());
        std::fs::remove_dir_all(&da).unwrap();
        std::fs::remove_dir_all(&db).unwrap();
    }

    #[test]
    fn dual_mode_alias_and_datagrams() {
        let d = tmpdir("c");
        let ns = ns_for(&d);
        // [::]:40000 also answers 127.0.0.1:40000.
        let s6 = sock(libc::SOCK_STREAM);
        let a6 = parse_ws(&v6([0; 16], 40000)).unwrap();
        assert_eq!(ns.bind(s6, a6, false, false), Ok(40000));
        // SAFETY: listen(2) on a socket this test owns; no pointers.
        assert_eq!(unsafe { libc::listen(s6, 1) }, 0);
        // SAFETY: sockaddr_un is plain C data; all-zero is a valid value.
        let mut sun: libc::sockaddr_un = unsafe { core::mem::zeroed() };
        let len = ns
            .dest(&v4([127, 0, 0, 1], 40000), false, false, &mut sun)
            .unwrap();
        let c = sock(libc::SOCK_STREAM);
        // SAFETY: `sun` is a live sockaddr_un whose first `len` bytes `dest` filled.
        assert_eq!(unsafe { libc::connect(c, (&raw const sun).cast(), len) }, 0);
        // A real IPv4 bind takes the name over from the alias.
        let s4 = sock(libc::SOCK_STREAM);
        let a4 = parse_ws(&v4([0, 0, 0, 0], 40000)).unwrap();
        assert_eq!(ns.bind(s4, a4, false, false), Ok(40000));
        ns.unbind(s6); // must not remove s4's real name
        assert!(ns.exists(false, false, 40000));
        assert!(!ns.exists(false, true, 40000));
        ns.unbind(s4);

        // IPV6_V6ONLY: [::]:40001 takes no IPv4 alias, so 127.0.0.1:40001 stays unreachable.
        let s6only = sock(libc::SOCK_STREAM);
        let a6only = parse_ws(&v6([0; 16], 40001)).unwrap();
        assert_eq!(
            ns.bind_v6only(s6only, a6only, false, false, true),
            Ok(40001)
        );
        assert!(ns.exists(false, true, 40001));
        assert!(!ns.exists(false, false, 40001));
        ns.unbind(s6only);

        // UDP: two bound sockets exchange datagrams; the sender's name reads back as its port.
        let r = sock(libc::SOCK_DGRAM);
        let rp = ns
            .bind(r, parse_ws(&v4([0, 0, 0, 0], 14550)).unwrap(), true, false)
            .unwrap();
        let s = sock(libc::SOCK_DGRAM);
        let sp = ns
            .bind(s, parse_ws(&v4([0, 0, 0, 0], 0)).unwrap(), true, false)
            .unwrap();
        let len = ns
            .dest(&v4([127, 0, 0, 1], rp), true, true, &mut sun)
            .unwrap();
        // SAFETY: a 3-byte static payload; `sun` is a live sockaddr_un whose first `len` bytes `dest` filled.
        let n = unsafe {
            libc::sendto(
                s,
                b"mav".as_ptr().cast(),
                3,
                0,
                (&raw const sun).cast(),
                len,
            )
        };
        assert_eq!(n, 3);
        // SAFETY: sockaddr_un is plain C data; all-zero is a valid value.
        let mut from: libc::sockaddr_un = unsafe { core::mem::zeroed() };
        let mut flen = core::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        let mut buf = [0u8; 8];
        // SAFETY: `buf` is a live 8-byte array; `from` is a live sockaddr_un and `flen` holds its size.
        let n = unsafe {
            libc::recvfrom(
                r,
                buf.as_mut_ptr().cast(),
                8,
                0,
                (&raw mut from).cast(),
                &mut flen,
            )
        };
        assert_eq!(n, 3);
        let fb =
            // SAFETY: recvfrom set `flen` to the bytes it wrote into `from`, at most its size.
            unsafe { core::slice::from_raw_parts((&raw const from).cast::<u8>(), flen as usize) };
        assert_eq!(ns.parse_sun(fb), Some(Some((true, false, sp))));
        // A TCP name is not a UDP name.
        assert!(!ns.exists(false, false, rp));
        ns.unbind(r);
        ns.unbind(s);
        for fd in [s6, c, s4, r, s] {
            // SAFETY: closes descriptors this test opened, each once.
            unsafe { libc::close(fd) };
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// WS-Discovery's shape: two SO_REUSEADDR sockets share 127.0.0.1:3702, a datagram to
    /// 239.255.255.250:3702 reaches both, a unicast one the first; streams cannot multicast.
    #[test]
    fn multicast_reaches_every_socket_sharing_the_port() {
        let d = tmpdir("m");
        let ns = ns_for(&d);
        let port = 3702;
        let lo = parse_ws(&v4([127, 0, 0, 1], port)).unwrap();
        let a = sock(libc::SOCK_DGRAM);
        let b = sock(libc::SOCK_DGRAM);
        let c = sock(libc::SOCK_DGRAM);
        assert_eq!(ns.bind(a, lo, true, true), Ok(port));
        assert_eq!(ns.bind(b, lo, true, true), Ok(port));
        // Without SO_REUSEADDR the port stays taken; a multicast address is not bindable.
        assert_eq!(ns.bind(c, lo, true, false), Err(libc::EADDRINUSE));
        let group = v4([239, 255, 255, 250], port);
        assert_eq!(
            ns.bind(c, parse_ws(&group).unwrap(), true, true),
            Err(libc::EADDRNOTAVAIL)
        );
        // The shared name reads back as the port.
        assert_eq!(
            ns.parse_sun_slot(&name_of(b, false)),
            Some(Some((true, false, port, 1)))
        );
        assert_eq!(
            ns.parse_sun(&name_of(b, false)),
            Some(Some((true, false, port)))
        );
        let s = sock(libc::SOCK_DGRAM);
        ns.bind(s, parse_ws(&v4([127, 0, 0, 1], 0)).unwrap(), true, false)
            .unwrap();
        // SAFETY: sockaddr_un is plain C data; all-zero is a valid value.
        let mut sun: libc::sockaddr_un = unsafe { core::mem::zeroed() };
        let len = ns.dest(&group, true, true, &mut sun).unwrap();
        let mut iov = libc::iovec {
            iov_base: b"hello".as_ptr() as *mut _,
            iov_len: 5,
        };
        // SAFETY: msghdr is plain C data; all-zero (null pointers, zero lengths) is a valid value.
        let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
        msg.msg_name = (&raw mut sun).cast();
        msg.msg_namelen = len;
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        // SAFETY: `msg` points at the live `sun` (namelen from `dest`) and one iovec over a 5-byte static payload.
        assert_eq!(unsafe { libc::sendmsg(s, &msg, 0) }, 5);
        assert_eq!(ns.fanout(s, &msg, &group, true), 1);
        let recv = |fd: i32| {
            let mut buf = [0u8; 8];
            // SAFETY: `buf` is a live 8-byte array for an 8-byte receive.
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), 8, libc::MSG_DONTWAIT) };
            (n == 5 && &buf[..5] == b"hello").then_some(())
        };
        assert!(recv(a).is_some());
        assert!(recv(b).is_some());
        // Unicast: the first name only; nothing is fanned out.
        let len = ns
            .dest(&v4([127, 0, 0, 1], port), true, true, &mut sun)
            .unwrap();
        msg.msg_namelen = len;
        // SAFETY: `msg` points at the live `sun` (namelen from `dest`) and one iovec over a 5-byte static payload.
        assert_eq!(unsafe { libc::sendmsg(s, &msg, 0) }, 5);
        assert_eq!(ns.fanout(s, &msg, &v4([127, 0, 0, 1], port), true), 0);
        assert!(recv(a).is_some());
        assert!(recv(b).is_none());
        // Streams: no multicast.
        assert_eq!(
            ns.dest(&group, false, false, &mut sun),
            Err(libc::ENETUNREACH)
        );
        // A UDP connect to a group is not a namespace destination either.
        assert_eq!(
            ns.dest(&group, true, false, &mut sun),
            Err(libc::ENETUNREACH)
        );
        // The first holder closes: the port stays taken for a bind without SO_REUSEADDR, a
        // unicast datagram reaches the sharer, and a new sharer takes the first name.
        ns.unbind(a);
        assert!(ns.exists(true, false, port));
        assert_eq!(ns.bind(c, lo, true, false), Err(libc::EADDRINUSE));
        let len = ns
            .dest(&v4([127, 0, 0, 1], port), true, true, &mut sun)
            .unwrap();
        msg.msg_name = (&raw mut sun).cast();
        msg.msg_namelen = len;
        // SAFETY: `msg` points at the live `sun` (namelen from `dest`) and one iovec over a 5-byte static payload.
        assert_eq!(unsafe { libc::sendmsg(s, &msg, 0) }, -1); // ENOENT: the glue drops ...
        assert_eq!(ns.fanout(s, &msg, &v4([127, 0, 0, 1], port), false), 1); // ... after this
        assert!(recv(b).is_some());
        ns.unbind(b);
        assert!(!ns.exists(true, false, port));
        for fd in [a, b, c, s] {
            // SAFETY: closes descriptors this test opened, each once.
            unsafe { libc::close(fd) };
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A datagram socket connected to the sink: sends succeed and are drained, far beyond
    /// what one receive buffer holds; the sink name is not a port name.
    #[test]
    fn sink_swallows_datagrams_to_unbound_ports() {
        let d = tmpdir("s");
        let ns = ns_for(&d);
        assert!(ns.start_sink());
        assert_eq!(parse_name(b"u-sink"), None);
        let s = sock(libc::SOCK_DGRAM);
        ns.bind(s, parse_ws(&v4([127, 0, 0, 1], 0)).unwrap(), true, false)
            .unwrap();
        assert_eq!(ns.sink_connect(s), Ok(()));
        let buf = [7u8; 1024];
        let mut sent = 0;
        for _ in 0..200_000 {
            // 20 MB through a 1 MB buffer while the drain thread reads: a full receiver
            // answers ENOBUFS (macOS AF_UNIX datagrams never block; ntdll drops those).
            // SAFETY: `buf` is a live 1024-byte array for a 1024-byte send.
            let n = unsafe { libc::send(s, buf.as_ptr().cast(), buf.len(), 0) };
            if n == 1024 {
                sent += 1;
                if sent == 20_000 {
                    break;
                }
            } else {
                assert_eq!(crate::host::errno(), libc::ENOBUFS);
                std::thread::yield_now();
            }
        }
        assert_eq!(sent, 20_000);
        // SAFETY: closes a descriptor this test opened, once.
        unsafe { libc::close(s) };
        // A fresh socket that was never connected still gets ENOTCONN.
        let t = sock(libc::SOCK_DGRAM);
        // SAFETY: `buf` is a live 1024-byte array; 4 bytes are sent.
        let n = unsafe { libc::send(t, buf.as_ptr().cast(), 4, 0) };
        assert_eq!(n, -1);
        // SAFETY: closes a descriptor this test opened, once.
        unsafe { libc::close(t) };
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn foreign_unix_names_are_not_ours() {
        let d = tmpdir("d");
        let ns = ns_for(&d);
        // SAFETY: sockaddr_un is plain C data; all-zero is a valid value.
        let mut sun: libc::sockaddr_un = unsafe { core::mem::zeroed() };
        ns.sun(false, false, 80, &mut sun);
        // SAFETY: `sun` sets sun_len to 2 + the path length, which Ns::new bounds below size_of::<sockaddr_un>().
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&raw const sun).cast::<u8>(),
                crate::host::sun_len(&sun) as usize,
            )
        };
        assert_eq!(ns.parse_sun(bytes), Some(Some((false, false, 80))));
        let mut other = bytes.to_vec();
        other[3] ^= 1; // a different directory
        assert_eq!(ns.parse_sun(&other), None);
        // the family's bytes: BSD's length byte and family byte; Linux's 2-byte family
        #[cfg(target_os = "macos")]
        let (unix, inet) = ([2, libc::AF_UNIX as u8], [16, libc::AF_INET as u8]);
        #[cfg(not(target_os = "macos"))]
        let (unix, inet) = (
            (libc::AF_UNIX as u16).to_ne_bytes(),
            (libc::AF_INET as u16).to_ne_bytes(),
        );
        assert_eq!(ns.parse_sun(&unix), Some(None)); // unnamed
        assert_eq!(ns.parse_sun(&[inet[0], inet[1], 0, 80]), None);
        assert!(Ns::new(&[b'a'; DIR_MAX + 1]).is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
