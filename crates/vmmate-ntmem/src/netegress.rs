// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! The engine's side of an `internet` environment's network broker (docs/designs/network.md;
//! the broker is crates/vmmate/src/egress/net.rs, outside the sandbox). Linked into the
//! wineserver (TCP connects), ntdll.so (UDP sends and receives) and, through ntdll.so's
//! exports, ws2_32.so (name lookups); called from engine lane patch 0001.
//!
//! On only when the controller set `VMMATE_EGRESS` (the broker's socket in the environment's
//! server directory) and `VMMATE_EGRESS_MODE=internet`. A guest can set these variables for
//! its own processes, but that gains nothing: the broker decides every request, and the
//! sandbox profile still denies every IP connect and every addressed send.
//!
//! - TCP: [`vmm_net_connect`] asks the broker (`C <ip> <port> <4|6> <app>`) and returns the
//!   host socket it hands over (connect in progress); the wineserver puts it in place of the
//!   namespace socket. [`vmm_net_closed`] tells the broker when the socket goes.
//! - UDP: a namespace datagram socket that sends to an off-machine address registers once per
//!   process (`U`), handing the broker a datagram socket connected to its own namespace name
//!   (the broker delivers replies there, never resolving a path itself), and gets a channel to
//!   the broker; each datagram carries a 32-byte header naming its far address
//!   ([`vmm_net_udp_send`], [`vmm_net_recv_fixup`]); the broker's deliveries also carry the
//!   association's tag, which the registration's reply named.
//! - Names: [`vmm_net_resolve`] (`A <name> <app>`).
//!
//! No allocation, no std.

use core::fmt::Write as _;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::netns;

/// The UDP header's length (crates/vmmate/src/egress/wire.rs `HDR_LEN`).
pub const HDR_LEN: usize = 32;
const MAGIC: [u8; 2] = *b"MV";
const VERSION: u8 = 2;
/// The association's tag (wire.rs `Tag`): the broker's deliveries carry it, so a datagram
/// from anyone else is never taken for one.
pub type Tag = [u8; 8];

static ON: AtomicU8 = AtomicU8::new(0); // 0 unknown, 1 off, 2 on

fn env_is(name: &core::ffi::CStr, want: &[u8]) -> bool {
    // SAFETY: getenv with a NUL-terminated name; the value is read before returning.
    unsafe {
        let v = libc::getenv(name.as_ptr());
        !v.is_null() && core::slice::from_raw_parts(v.cast::<u8>(), libc::strlen(v)) == want
    }
}

fn broker_path() -> Option<&'static [u8]> {
    // SAFETY: getenv with a NUL-terminated name; the environment block outlives every caller
    // (nothing in Wine's unix side unsets VMMATE_EGRESS).
    unsafe {
        let v = libc::getenv(c"VMMATE_EGRESS".as_ptr());
        if v.is_null() {
            return None;
        }
        let s = core::slice::from_raw_parts(v.cast::<u8>(), libc::strlen(v));
        (!s.is_empty() && s.len() < 104).then_some(s)
    }
}

/// 1 when this process belongs to an `internet` environment.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_net_on() -> i32 {
    let v = match ON.load(Ordering::Relaxed) {
        0 => {
            let on = broker_path().is_some() && env_is(c"VMMATE_EGRESS_MODE", b"internet");
            let v = if on { 2 } else { 1 };
            ON.store(v, Ordering::Relaxed);
            v
        }
        v => v,
    };
    i32::from(v == 2)
}

/// A small text buffer (requests are at most a few hundred bytes).
struct Buf {
    b: [u8; 320],
    n: usize,
}

impl Buf {
    fn new() -> Buf {
        Buf { b: [0; 320], n: 0 }
    }
    fn bytes(&self) -> &[u8] {
        &self.b[..self.n]
    }
}

impl core::fmt::Write for Buf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let s = s.as_bytes();
        if self.n + s.len() > self.b.len() {
            return Err(core::fmt::Error);
        }
        self.b[self.n..self.n + s.len()].copy_from_slice(s);
        self.n += s.len();
        Ok(())
    }
}

/// An app name as the broker keeps it: ASCII letters, digits and `._+-`, at most 64 bytes;
/// anything else is `?` (the broker re-checks).
fn app_str<'a>(app: *const libc::c_char) -> &'a str {
    if app.is_null() {
        return "?";
    }
    // SAFETY: caller passes NULL or a NUL-terminated string that outlives the call (every use
    // here ends before the exported function returns).
    let s = unsafe { core::slice::from_raw_parts(app.cast::<u8>(), libc::strlen(app)) };
    if s.is_empty()
        || s.len() > 64
        || !s
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return "?";
    }
    // SAFETY: checked ASCII just above.
    unsafe { core::str::from_utf8_unchecked(s) }
}

/// One request to the broker: send `req` (with `send_fd` attached when >= 0), read the reply
/// line into `reply` and the descriptor that came with it. Returns (reply length, fd or -1),
/// or Err(errno) when the broker cannot be reached.
fn exchange(req: &[u8], send_fd: i32, reply: &mut [u8]) -> Result<(usize, i32), i32> {
    exchange_within(req, send_fd, reply, 15_000)
}

/// [`exchange`] with each send and receive bounded by `ms` milliseconds.
fn exchange_within(
    req: &[u8],
    send_fd: i32,
    reply: &mut [u8],
    ms: u32,
) -> Result<(usize, i32), i32> {
    let path = broker_path().ok_or(libc::ENETUNREACH)?;
    // SAFETY: plain socket calls on our own descriptor and stack buffers; every descriptor
    // received is either returned or closed.
    unsafe {
        let s = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
        if s < 0 {
            return Err(crate::host::errno());
        }
        libc::fcntl(s, libc::F_SETFD, libc::FD_CLOEXEC);
        crate::host::no_sigpipe(s);
        let tv = libc::timeval {
            tv_sec: (ms / 1000) as _,
            tv_usec: ((ms % 1000) * 1000) as _,
        };
        let tvl = core::mem::size_of::<libc::timeval>() as u32;
        libc::setsockopt(
            s,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const tv).cast(),
            tvl,
        );
        libc::setsockopt(
            s,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&raw const tv).cast(),
            tvl,
        );
        let mut sun: libc::sockaddr_un = core::mem::zeroed();
        sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (d, &c) in sun.sun_path.iter_mut().zip(path) {
            *d = c as libc::c_char;
        }
        crate::host::set_sun_len(&mut sun, (2 + path.len()) as u8);
        if libc::connect(
            s,
            (&raw const sun).cast(),
            u32::from(crate::host::sun_len(&sun)),
        ) != 0
        {
            let e = crate::host::errno();
            libc::close(s);
            return Err(e);
        }
        // the request, with its descriptor
        let mut iov = libc::iovec {
            iov_base: req.as_ptr() as *mut _,
            iov_len: req.len(),
        };
        let mut cbuf = [0u64; 4]; // CMSG_SPACE(4) = 16 bytes on Darwin, 8-aligned
        let mut m: libc::msghdr = core::mem::zeroed();
        m.msg_iov = &mut iov;
        m.msg_iovlen = 1;
        if send_fd >= 0 {
            m.msg_control = cbuf.as_mut_ptr().cast();
            m.msg_controllen = libc::CMSG_SPACE(4) as _;
            let c = libc::CMSG_FIRSTHDR(&m);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(4) as _;
            core::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<i32>(), send_fd);
        }
        if libc::sendmsg(s, &m, 0) != req.len() as isize {
            let e = crate::host::errno();
            libc::close(s);
            return Err(if e == 0 { libc::EIO } else { e });
        }
        let mut got = 0usize;
        let mut fd = -1;
        while got < reply.len() && !reply[..got].contains(&b'\n') {
            let mut iov = libc::iovec {
                iov_base: reply[got..].as_mut_ptr().cast(),
                iov_len: reply.len() - got,
            };
            let mut cbuf = [0u64; 8];
            let mut m: libc::msghdr = core::mem::zeroed();
            m.msg_iov = &mut iov;
            m.msg_iovlen = 1;
            m.msg_control = cbuf.as_mut_ptr().cast();
            m.msg_controllen = core::mem::size_of_val(&cbuf) as _;
            let n = libc::recvmsg(s, &mut m, 0);
            if n < 0 && crate::host::errno() == libc::EINTR {
                continue;
            }
            if n <= 0 {
                break;
            }
            // only the bytes the kernel filled: after MSG_CTRUNC a header still counts every
            // descriptor sent, and reading past cbuf would close descriptors that are not ours
            let end = cbuf.as_ptr() as usize
                + (m.msg_controllen as usize).min(core::mem::size_of_val(&cbuf));
            let mut c = libc::CMSG_FIRSTHDR(&m);
            while !c.is_null() && (c as usize) < end {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(c) as usize;
                    let claimed = (c as usize).saturating_add((*c).cmsg_len as usize);
                    let k = claimed.min(end).saturating_sub(data) / 4;
                    for i in 0..k {
                        let f = core::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<i32>().add(i));
                        if f < 0 {
                            continue;
                        }
                        if fd < 0 {
                            fd = f;
                            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                        } else {
                            libc::close(f);
                        }
                    }
                }
                c = libc::CMSG_NXTHDR(&m, c);
            }
            got += n as usize;
        }
        // closing our end tells the broker the descriptor arrived (it keeps its copy until then)
        libc::close(s);
        Ok((got, fd))
    }
}

/// A Windows address as an IP and port (v4-mapped IPv6 as IPv4).
fn ws_ip(ws: &[u8]) -> Option<(IpAddr, u16)> {
    let family = u16::from_le_bytes([*ws.first()?, *ws.get(1)?]);
    let port = u16::from_be_bytes([*ws.get(2)?, *ws.get(3)?]);
    match family {
        netns::WS_AF_INET if ws.len() >= netns::WS_SOCKADDR_IN => {
            Some((IpAddr::V4(Ipv4Addr::new(ws[4], ws[5], ws[6], ws[7])), port))
        }
        netns::WS_AF_INET6 if ws.len() >= netns::WS_SOCKADDR_IN6 => {
            let mut o = [0u8; 16];
            o.copy_from_slice(&ws[8..24]);
            let v6 = Ipv6Addr::from(o);
            Some(match v6.to_ipv4_mapped() {
                Some(v4) => (IpAddr::V4(v4), port),
                None => (IpAddr::V6(v6), port),
            })
        }
        _ => None,
    }
}

/// `C`: a TCP connection from the broker. Returns the host socket (connect in progress) and
/// the broker's id for it in `*id`, or -errno: -ENETUNREACH for a destination or switch the
/// broker refuses, the connect's own error, or the broker unreachable.
///
/// # Safety
/// `ws` is valid for `ws_len` bytes; `app` is NULL or NUL-terminated; `id` NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_net_connect(
    ws: *const u8,
    ws_len: u32,
    v6_socket: i32,
    app: *const libc::c_char,
    id: *mut u32,
) -> i32 {
    if ws.is_null() || vmm_net_on() == 0 {
        return -libc::ENETUNREACH;
    }
    // SAFETY: caller contract.
    let Some((ip, port)) = ws_ip(unsafe { core::slice::from_raw_parts(ws, ws_len as usize) })
    else {
        return -libc::EAFNOSUPPORT;
    };
    let mut req = Buf::new();
    let fam = if v6_socket != 0 { 6 } else { 4 };
    if writeln!(req, "C {ip} {port} {fam} {}", app_str(app)).is_err() {
        return -libc::EINVAL;
    }
    let mut reply = [0u8; 128];
    let (n, fd) = match exchange(req.bytes(), -1, &mut reply) {
        Ok(r) => r,
        Err(_) => return -libc::ENETUNREACH,
    };
    let line = &reply[..n];
    if line.starts_with(b"OK ") && fd >= 0 {
        if !id.is_null() {
            let digits = &line[3..line.iter().position(|&b| b == b'\n').unwrap_or(n)];
            let mut v: u32 = 0;
            for &d in digits {
                if !d.is_ascii_digit() {
                    break;
                }
                v = v.wrapping_mul(10).wrapping_add(u32::from(d - b'0'));
            }
            // SAFETY: caller contract.
            unsafe { *id = v };
        }
        return fd;
    }
    if fd >= 0 {
        // SAFETY: ours.
        unsafe { libc::close(fd) };
    }
    // "NO connect <errno>": the host's own connect failed at once
    if let Some(rest) = line.strip_prefix(b"NO connect ") {
        let mut e: i32 = 0;
        for &d in rest {
            if !d.is_ascii_digit() {
                break;
            }
            e = e.saturating_mul(10).saturating_add(i32::from(d - b'0'));
        }
        if e > 0 {
            return -e;
        }
    }
    -libc::ENETUNREACH
}

/// `X`: the wineserver closed a brokered TCP socket. The broker shuts its duplicate down and
/// forgets it. Its answer is waited for (at most 250 ms each) and the notice sent again up to
/// three times when none came (a broker flooded with requests may drop one: review finding 2),
/// since a lost notice leaves the broker's duplicate holding the connection open.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_net_closed(id: u32) {
    if id == 0 || vmm_net_on() == 0 {
        return;
    }
    let mut req = Buf::new();
    if writeln!(req, "X {id}").is_err() {
        return;
    }
    for _ in 0..3 {
        let mut reply = [0u8; 32];
        match exchange_within(req.bytes(), -1, &mut reply, 250) {
            // "OK" or "NO ...": the broker read it
            Ok((n, fd)) if n >= 2 => {
                if fd >= 0 {
                    // SAFETY: not expected; ours.
                    unsafe { libc::close(fd) };
                }
                return;
            }
            Ok((_, fd)) if fd >= 0 => {
                // SAFETY: not expected; ours.
                unsafe { libc::close(fd) };
            }
            _ => {}
        }
    }
}

/// The namespace name (v6, port) of a datagram socket, from its bound AF_UNIX name.
fn own_name(fd: i32) -> Option<(bool, u16, libc::sockaddr_un, u32)> {
    let ns = netns::global_ns()?;
    // SAFETY: getsockname into a sockaddr_un-sized buffer.
    unsafe {
        let mut sun: libc::sockaddr_un = core::mem::zeroed();
        let mut len = core::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        if libc::getsockname(fd, (&raw mut sun).cast(), &mut len) != 0 {
            return None;
        }
        let bytes = core::slice::from_raw_parts(
            (&raw const sun).cast::<u8>(),
            (len as usize).min(core::mem::size_of::<libc::sockaddr_un>()),
        );
        match ns.parse_sun_slot(bytes) {
            Some(Some((true, v6, port, _))) => Some((v6, port, sun, len)),
            _ => None,
        }
    }
}

/// `P`: the namespace datagram socket `fd` was connected to `ws` (or disconnected: `ws` NULL).
/// Its no-address sends then go to that peer. Returns 0, or an errno value.
///
/// # Safety
/// `ws` is NULL or valid for `ws_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_net_peer(fd: i32, ws: *const u8, ws_len: u32) -> i32 {
    if vmm_net_on() == 0 {
        return 0;
    }
    let Some((v6, port, _, _)) = own_name(fd) else {
        return libc::EINVAL;
    };
    let fam = if v6 { 6 } else { 4 };
    let mut req = Buf::new();
    let r = if ws.is_null() {
        writeln!(req, "P {fam} {port} -")
    } else {
        // SAFETY: caller contract.
        match ws_ip(unsafe { core::slice::from_raw_parts(ws, ws_len as usize) }) {
            Some((ip, p)) => writeln!(req, "P {fam} {port} {ip} {p}"),
            None => return libc::EAFNOSUPPORT,
        }
    };
    if r.is_err() {
        return libc::EINVAL;
    }
    let mut reply = [0u8; 16];
    match exchange(req.bytes(), -1, &mut reply) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

/// 1 if the Windows address is an off-machine unicast destination the broker may carry (IPv4
/// as netns's default route does, or IPv6 outside loopback, link-local and multicast), in an
/// internet environment; 0 otherwise. A UDP connect to it goes to the namespace's sink, with
/// the broker told the peer (`vmm_net_peer`).
///
/// # Safety
/// `ws` is NULL or valid for `ws_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_net_offlink(ws: *const u8, ws_len: u32) -> i32 {
    if ws.is_null() || vmm_net_on() == 0 {
        return 0;
    }
    // SAFETY: caller contract.
    let b = unsafe { core::slice::from_raw_parts(ws, ws_len as usize) };
    match netns::parse_ws(b) {
        Some(a) if a.kind == netns::Kind::Other => {}
        _ => return 0,
    }
    match ws_ip(b) {
        Some((IpAddr::V4(v4), _)) => {
            let o = v4.octets();
            i32::from(o != [255, 255, 255, 255] && o[0] & 0xf0 != 0xe0 && o[0] != 0)
        }
        Some((IpAddr::V6(v6), _)) => {
            let s = v6.segments();
            i32::from(s[0] & 0xff00 != 0xff00 && s[0] & 0xffc0 != 0xfe80 && !v6.is_unspecified())
        }
        None => 0,
    }
}

/// 1 if `fd` is a namespace datagram socket connected to the namespace's sink: a UDP socket
/// connected to an off-machine peer (or to a port nobody holds), whose no-address sends go to
/// the broker in an internet environment.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_net_sink_connected(fd: i32) -> i32 {
    if vmm_net_on() == 0 {
        return 0;
    }
    let Some(ns) = netns::global_ns() else {
        return 0;
    };
    let mut want = [0u8; 110];
    let wl = ns.sink_path_pub(&mut want);
    // SAFETY: getpeername into a sockaddr_un-sized buffer.
    unsafe {
        let mut sun: libc::sockaddr_un = core::mem::zeroed();
        let mut len = core::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        if libc::getpeername(fd, (&raw mut sun).cast(), &mut len) != 0 {
            return 0;
        }
        let p = core::slice::from_raw_parts(sun.sun_path.as_ptr().cast::<u8>(), sun.sun_path.len());
        let p = &p[..p.iter().position(|&c| c == 0).unwrap_or(p.len())];
        i32::from(p == &want[..wl])
    }
}

/// The per-process channels to the broker: (v6, port) of the namespace socket -> channel fd.
struct Chan {
    used: bool,
    v6: bool,
    port: u16,
    fd: i32,
    tick: u32,
    tag: Tag,
}

const CHANS: usize = 64;

struct Table {
    lock: AtomicBool,
    slots: core::cell::UnsafeCell<[Chan; CHANS]>,
    tick: core::cell::UnsafeCell<u32>,
}

// SAFETY: every access holds `lock` (a spin lock: the critical sections are a few loads).
unsafe impl Sync for Table {}

const EMPTY: Chan = Chan {
    used: false,
    v6: false,
    port: 0,
    fd: -1,
    tick: 0,
    tag: [0; 8],
};
static TABLE: Table = Table {
    lock: AtomicBool::new(false),
    slots: core::cell::UnsafeCell::new([EMPTY; CHANS]),
    tick: core::cell::UnsafeCell::new(0),
};

fn with_table<R>(f: impl FnOnce(&mut [Chan; CHANS], &mut u32) -> R) -> R {
    while TABLE
        .lock
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: the lock is held.
    let r = unsafe { f(&mut *TABLE.slots.get(), &mut *TABLE.tick.get()) };
    TABLE.lock.store(false, Ordering::Release);
    r
}

fn chan_get(v6: bool, port: u16) -> i32 {
    with_table(|t, tick| {
        *tick = tick.wrapping_add(1);
        for c in t.iter_mut() {
            if c.used && c.v6 == v6 && c.port == port {
                c.tick = *tick;
                return c.fd;
            }
        }
        -1
    })
}

/// The tag of this process's channel for (v6, port), if it has one.
fn chan_tag(v6: bool, port: u16) -> Option<Tag> {
    with_table(|t, _| {
        t.iter()
            .find(|c| c.used && c.v6 == v6 && c.port == port)
            .map(|c| c.tag)
    })
}

fn chan_put(v6: bool, port: u16, fd: i32, tag: Tag) {
    let old = with_table(|t, tick| {
        *tick = tick.wrapping_add(1);
        let i = t
            .iter()
            .position(|c| !c.used)
            .unwrap_or_else(|| (0..CHANS).min_by_key(|&i| t[i].tick).unwrap_or(0));
        let old = if t[i].used { t[i].fd } else { -1 };
        t[i] = Chan {
            used: true,
            v6,
            port,
            fd,
            tick: *tick,
            tag,
        };
        old
    });
    if old >= 0 {
        // SAFETY: an evicted channel of ours.
        unsafe { libc::close(old) };
    }
}

fn chan_drop(v6: bool, port: u16, fd: i32) {
    let gone = with_table(|t, _| {
        for c in t.iter_mut() {
            if c.used && c.v6 == v6 && c.port == port && c.fd == fd {
                c.used = false;
                return true;
            }
        }
        false
    });
    if gone {
        // SAFETY: the channel was ours and is out of the table.
        unsafe { libc::close(fd) };
    }
}

/// Register the namespace socket (v6, port) named `sun` with the broker: hand it a datagram
/// socket connected to that name, get the channel.
fn register(v6: bool, port: u16, sun: &libc::sockaddr_un, sun_len: u32, app: &str) -> i32 {
    // SAFETY: a new AF_UNIX datagram socket of ours, connected to our own namespace name (the
    // sandbox resolves that path, as for any send of ours), closed after the exchange.
    unsafe {
        let x = libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0);
        if x < 0 {
            return -1;
        }
        if libc::connect(x, (sun as *const libc::sockaddr_un).cast(), sun_len) != 0 {
            libc::close(x);
            return -1;
        }
        let mut req = Buf::new();
        let fam = if v6 { 6 } else { 4 };
        let r = writeln!(req, "U {fam} {port} {app}");
        let mut reply = [0u8; 64];
        let got = if r.is_ok() {
            exchange(req.bytes(), x, &mut reply)
        } else {
            Err(libc::EINVAL)
        };
        libc::close(x);
        match got {
            Ok((n, fd)) if fd >= 0 && parse_tag(&reply[..n]).is_some() => {
                chan_put(v6, port, fd, parse_tag(&reply[..n]).unwrap_or_default());
                fd
            }
            Ok((_, fd)) => {
                if fd >= 0 {
                    libc::close(fd);
                }
                -1
            }
            Err(_) => -1,
        }
    }
}

/// The tag in a `U` reply (`OK <16 hex digits>`).
fn parse_tag(line: &[u8]) -> Option<Tag> {
    let hex = line.strip_prefix(b"OK ")?;
    let hex = hex.strip_suffix(b"\n").unwrap_or(hex);
    if hex.len() != 16 {
        return None;
    }
    let mut t = [0u8; 8];
    for (i, pair) in hex.chunks(2).enumerate() {
        let d = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        t[i] = d(pair[0])? << 4 | d(pair[1])?;
    }
    Some(t)
}

/// The UDP header for a far address (None: the association's connected peer).
fn header(to: Option<(IpAddr, u16)>) -> [u8; HDR_LEN] {
    let mut b = [0u8; HDR_LEN];
    b[..2].copy_from_slice(&MAGIC);
    b[2] = VERSION;
    if let Some((ip, port)) = to {
        b[4..6].copy_from_slice(&port.to_be_bytes());
        match ip {
            IpAddr::V4(v4) => {
                b[3] = 4;
                b[8..12].copy_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                b[3] = 6;
                b[8..24].copy_from_slice(&v6.octets());
            }
        }
    }
    b
}

/// Decode a header from the broker (the far address a datagram came from) carrying `tag`.
pub fn decode_header(b: &[u8], tag: &Tag) -> Option<(IpAddr, u16)> {
    if b.len() < HDR_LEN
        || b[..2] != MAGIC
        || b[2] != VERSION
        || b[6..8] != [0, 0]
        || b[24..32] != tag[..]
    {
        return None;
    }
    let port = u16::from_be_bytes([b[4], b[5]]);
    match b[3] {
        4 if b[12..24].iter().all(|&x| x == 0) => {
            Some((IpAddr::V4(Ipv4Addr::new(b[8], b[9], b[10], b[11])), port))
        }
        6 => {
            let mut o = [0u8; 16];
            o.copy_from_slice(&b[8..24]);
            Some((IpAddr::V6(Ipv6Addr::from(o)), port))
        }
        _ => None,
    }
}

/// Send one datagram of the namespace socket `fd` (its payload in `iov`, `iovcnt` entries) to
/// the internet through the broker: to the Windows address `ws`, or, `ws` NULL, to the peer the
/// socket is connected to. Returns 1 when the datagram is handled (sent to the broker, or
/// dropped as a congested or refusing network drops it: the caller counts it as sent), 0 when
/// it is not one for the broker (the caller goes on as before).
///
/// # Safety
/// `iov` points to `iovcnt` valid `struct iovec`; `ws` is NULL or valid for `ws_len` bytes;
/// `app` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_net_udp_send(
    fd: i32,
    iov: *const libc::c_void,
    iovcnt: u32,
    ws: *const u8,
    ws_len: u32,
    app: *const libc::c_char,
) -> i32 {
    if vmm_net_on() == 0 || (iov.is_null() && iovcnt != 0) {
        return 0;
    }
    let to = if ws.is_null() {
        None
    } else {
        // SAFETY: caller contract.
        match ws_ip(unsafe { core::slice::from_raw_parts(ws, ws_len as usize) }) {
            Some(a) => Some(a),
            None => return 0,
        }
    };
    let Some((v6, port, sun, sun_len)) = own_name(fd) else {
        return 0;
    };
    let hdr = header(to);
    const MAX_IOV: usize = 64;
    if iovcnt as usize >= MAX_IOV {
        return 1; // a datagram in more than 63 pieces: dropped (none seen in practice)
    }
    let mut v = [libc::iovec {
        iov_base: core::ptr::null_mut(),
        iov_len: 0,
    }; MAX_IOV];
    v[0] = libc::iovec {
        iov_base: hdr.as_ptr() as *mut _,
        iov_len: HDR_LEN,
    };
    // SAFETY: caller contract: iovcnt iovecs at iov.
    let user = unsafe { core::slice::from_raw_parts(iov.cast::<libc::iovec>(), iovcnt as usize) };
    v[1..=user.len()].copy_from_slice(user);
    let app = app_str(app);
    for attempt in 0..2 {
        let mut ch = chan_get(v6, port);
        if ch < 0 {
            ch = register(v6, port, &sun, sun_len, app);
            if ch < 0 {
                return 1; // refused or unreachable: the datagram is lost, as on a network
            }
        }
        // SAFETY: sendmsg on our channel with live buffers.
        let n = unsafe {
            let mut m: libc::msghdr = core::mem::zeroed();
            m.msg_iov = v.as_mut_ptr();
            m.msg_iovlen = (user.len() + 1) as _;
            libc::sendmsg(ch, &m, libc::MSG_DONTWAIT)
        };
        if n >= 0 {
            return 1;
        }
        match crate::host::errno() {
            libc::EAGAIN | libc::ENOBUFS | libc::EMSGSIZE => return 1,
            libc::EINTR if attempt == 0 => continue,
            _ => {
                // the broker ended the association (idle, switched off, socket gone): again once
                chan_drop(v6, port, ch);
            }
        }
    }
    1
}

/// The tag the broker's deliveries to the namespace socket `fd` carry: this process's
/// channel's, or, when this process never sent on the socket (it shares it with the one that
/// did), from a registration of its own (the broker answers with the association's tag).
fn delivery_tag(fd: i32) -> Option<Tag> {
    let (v6, port, sun, sun_len) = own_name(fd)?;
    if let Some(t) = chan_tag(v6, port) {
        return Some(t);
    }
    if register(v6, port, &sun, sun_len, "?") < 0 {
        return None;
    }
    chan_tag(v6, port)
}

/// Fix up a datagram received on the namespace socket `fd` of an internet environment into a
/// scratch iovec (`scratch`, [`HDR_LEN`] bytes) followed by the caller's `iov`: `got` bytes
/// arrived from the AF_UNIX sender `from` (`from_len` bytes; unnamed for the broker's
/// deliveries).
///
/// - From the broker (an unnamed sender and a valid header carrying the association's tag,
///   which only the broker and this environment's registrations know): the payload is already
///   in `iov`; the far address is written to `name_out` as a host `sockaddr_in`/`sockaddr_in6`
///   (`*name_len`), and the payload length is returned. Review finding 11 (2026-10-27): any
///   unnamed sender's datagram with a well-formed header used to be taken for the broker's.
/// - From a namespace peer: the first bytes landed in `scratch`; the datagram is moved into
///   `iov` (MSG_TRUNC in `*msg_flags` when it does not fit), `from` is copied to `name_out`
///   unchanged, and its length in `iov` is returned.
///
/// # Safety
/// `scratch` is valid for HDR_LEN bytes; `iov` for `iovcnt` iovecs whose buffers are writable;
/// `from` for `from_len` bytes; `name_out` for `*name_len` bytes (at least 28); `msg_flags`
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_net_recv_fixup(
    fd: i32,
    scratch: *const u8,
    iov: *const libc::c_void,
    iovcnt: u32,
    got: i64,
    from: *const u8,
    from_len: u32,
    name_out: *mut u8,
    name_len: *mut u32,
    msg_flags: *mut i32,
) -> i64 {
    // the tag is looked up only for what may be a delivery (an unnamed sender, the magic)
    let maybe = got >= HDR_LEN as i64
        && !scratch.is_null()
        // SAFETY: caller contract (scratch valid for HDR_LEN bytes; from for from_len).
        && unsafe { *scratch == MAGIC[0] && *scratch.add(1) == MAGIC[1] }
        && (from.is_null()
            || from_len <= 2
            // SAFETY: as above.
            || unsafe { *from.add(2) } == 0);
    let tag = if maybe { delivery_tag(fd) } else { None };
    // SAFETY: caller contract, passed on.
    unsafe {
        fixup(
            tag.as_ref(),
            scratch,
            iov,
            iovcnt,
            got,
            from,
            from_len,
            name_out,
            name_len,
            msg_flags,
        )
    }
}

/// [`vmm_net_recv_fixup`] with the association's tag known (None: nothing is a delivery).
///
/// # Safety
/// As [`vmm_net_recv_fixup`].
#[allow(
    clippy::too_many_arguments,
    reason = "the exported fixup's arguments, plus the tag"
)]
unsafe fn fixup(
    tag: Option<&Tag>,
    scratch: *const u8,
    iov: *const libc::c_void,
    iovcnt: u32,
    got: i64,
    from: *const u8,
    from_len: u32,
    name_out: *mut u8,
    name_len: *mut u32,
    msg_flags: *mut i32,
) -> i64 {
    if got < 0
        || scratch.is_null()
        || name_out.is_null()
        || name_len.is_null()
        || msg_flags.is_null()
    {
        return got;
    }
    // SAFETY: caller contract for every pointer below.
    let (scratch, iov, cap) = unsafe {
        (
            core::slice::from_raw_parts(scratch, HDR_LEN),
            core::slice::from_raw_parts(iov.cast::<libc::iovec>(), iovcnt as usize),
            *name_len as usize,
        )
    };
    let got = got as usize;
    let unnamed = from.is_null() || from_len <= 2 || {
        // SAFETY: caller contract.
        let f = unsafe { core::slice::from_raw_parts(from, from_len as usize) };
        f.get(2).is_none_or(|&c| c == 0)
    };
    if unnamed
        && got >= HDR_LEN
        && cap >= 28
        && let Some(tag) = tag
        && let Some((ip, port)) = decode_header(scratch, tag)
    {
        {
            // SAFETY: name_out is valid for cap >= 28 bytes.
            let out = unsafe { core::slice::from_raw_parts_mut(name_out, cap) };
            out[..28].fill(0);
            let n = match ip {
                IpAddr::V4(v4) => {
                    out[0] = 16;
                    out[1] = libc::AF_INET as u8;
                    out[2..4].copy_from_slice(&port.to_be_bytes());
                    out[4..8].copy_from_slice(&v4.octets());
                    16
                }
                IpAddr::V6(v6) => {
                    out[0] = 28;
                    out[1] = libc::AF_INET6 as u8;
                    out[2..4].copy_from_slice(&port.to_be_bytes());
                    out[8..24].copy_from_slice(&v6.octets());
                    28
                }
            };
            // SAFETY: caller contract.
            unsafe { *name_len = n };
            return (got - HDR_LEN) as i64;
        }
    }
    // a namespace peer's datagram: scratch holds its first bytes
    let first = got.min(HDR_LEN);
    let rest = got - first;
    let total: usize = iov.iter().map(|v| v.iov_len).sum();
    let keep = (first + rest).min(total);
    // move iov[0..rest] right by `first` (within `total`), then put scratch in front: walk the
    // flat view backwards one byte at a time across iovecs (a datagram is at most 64 KiB)
    let byte_at = |i: usize| -> *mut u8 {
        let mut i = i;
        for v in iov {
            if i < v.iov_len {
                // SAFETY: i < iov_len of this iovec (caller contract: writable).
                return unsafe { v.iov_base.cast::<u8>().add(i) };
            }
            i -= v.iov_len;
        }
        core::ptr::null_mut()
    };
    if iov.len() == 1 {
        let base = iov[0].iov_base.cast::<u8>();
        let moved = rest.min(total.saturating_sub(first));
        // SAFETY: both ranges lie inside iov[0] (moved + first <= total).
        unsafe {
            core::ptr::copy(base, base.add(first), moved);
            core::ptr::copy_nonoverlapping(scratch.as_ptr(), base, first.min(total));
        }
    } else {
        let mut i = keep;
        while i > first {
            i -= 1;
            let (d, s) = (byte_at(i), byte_at(i - first));
            if !d.is_null() && !s.is_null() {
                // SAFETY: both inside the caller's writable buffers.
                unsafe { *d = *s };
            }
        }
        for (k, &b) in scratch[..first].iter().enumerate().take(total) {
            let d = byte_at(k);
            if !d.is_null() {
                // SAFETY: as above.
                unsafe { *d = b };
            }
        }
    }
    if first + rest > total {
        // SAFETY: caller contract.
        unsafe { *msg_flags |= libc::MSG_TRUNC };
    }
    let n = (from_len as usize).min(cap);
    if n > 0 && !from.is_null() {
        // SAFETY: caller contract (from_len readable, cap writable).
        unsafe { core::ptr::copy_nonoverlapping(from, name_out, n) };
    }
    // SAFETY: caller contract.
    unsafe { *name_len = n as u32 };
    keep as i64
}

/// `A`: the addresses of a host name from the broker (the Mac's resolver, the policy applied).
/// Writes up to `cap` entries of 17 bytes to `out` (a family byte, 4 or 6, then 16 address
/// bytes, IPv4 in the first 4) and returns how many; 0 when not applicable (not an internet
/// environment); -1 when the name has no address the environment may reach.
///
/// # Safety
/// `node` is NULL or NUL-terminated; `app` NULL or NUL-terminated; `out` valid for 17 * cap
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_net_resolve(
    node: *const libc::c_char,
    app: *const libc::c_char,
    out: *mut u8,
    cap: u32,
) -> i32 {
    if node.is_null() || out.is_null() || vmm_net_on() == 0 {
        return 0;
    }
    // SAFETY: caller contract.
    let name = unsafe { core::slice::from_raw_parts(node.cast::<u8>(), libc::strlen(node)) };
    if name.is_empty()
        || name.len() > 253
        || !name
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return -1;
    }
    // SAFETY: checked ASCII.
    let name = unsafe { core::str::from_utf8_unchecked(name) };
    let mut req = Buf::new();
    if writeln!(req, "A {name} {}", app_str(app)).is_err() {
        return -1;
    }
    let mut reply = [0u8; 1024];
    let n = match exchange(req.bytes(), -1, &mut reply) {
        Ok((n, fd)) => {
            if fd >= 0 {
                // SAFETY: not expected; ours.
                unsafe { libc::close(fd) };
            }
            n
        }
        Err(_) => return -1,
    };
    let line = &reply[..n];
    let Some(rest) = line.strip_prefix(b"OK ") else {
        return -1;
    };
    let rest = &rest[..rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len())];
    let Ok(text) = core::str::from_utf8(rest) else {
        return -1;
    };
    // SAFETY: caller contract.
    let out = unsafe { core::slice::from_raw_parts_mut(out, 17 * cap as usize) };
    let mut k = 0usize;
    for tok in text.split(' ') {
        if k >= cap as usize {
            break;
        }
        let e = &mut out[17 * k..17 * k + 17];
        e.fill(0);
        match tok.parse::<IpAddr>() {
            Ok(IpAddr::V4(v4)) => {
                e[0] = 4;
                e[1..5].copy_from_slice(&v4.octets());
            }
            Ok(IpAddr::V6(v6)) => {
                e[0] = 6;
                e[1..17].copy_from_slice(&v6.octets());
            }
            Err(_) => continue,
        }
        k += 1;
    }
    if k == 0 { -1 } else { k as i32 }
}

/// Replace a brokered socket's local address (a Windows SOCKADDR_IN/IN6 the wineserver keeps)
/// with the virtual adapter's (192.0.2.2, or ::ffff:192.0.2.2 on a dual-mode socket), keeping
/// the port: apps see the environment's network, never the Mac's own addresses.
///
/// # Safety
/// `ws` is NULL or valid for `ws_len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_net_mask_local(ws: *mut u8, ws_len: u32) {
    if ws.is_null() {
        return;
    }
    // SAFETY: caller contract.
    let b = unsafe { core::slice::from_raw_parts_mut(ws, ws_len as usize) };
    if b.len() < 2 {
        return;
    }
    match u16::from_le_bytes([b[0], b[1]]) {
        netns::WS_AF_INET if b.len() >= netns::WS_SOCKADDR_IN => {
            b[4..8].copy_from_slice(&netns::VIRTUAL_V4);
        }
        netns::WS_AF_INET6 if b.len() >= netns::WS_SOCKADDR_IN6 => {
            let a = &mut b[8..24];
            if a[..10].iter().all(|&x| x == 0) && a[10] == 0xff && a[11] == 0xff {
                a[12..16].copy_from_slice(&netns::VIRTUAL_V4);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_matches_the_broker_layout() {
        let h = header(Some((IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), 53)));
        assert_eq!(&h[..8], &[b'M', b'V', 2, 4, 0, 53, 0, 0]);
        assert_eq!(&h[8..12], &[1, 2, 3, 4]);
        assert_eq!(&h[24..32], &[0; 8], "the guest's header carries no tag");
        assert_eq!(
            decode_header(&h, &[0; 8]),
            Some((IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), 53))
        );
        assert_eq!(decode_header(&h, &[1; 8]), None, "another tag");
        let v6: Ipv6Addr = "2606:4700::1111".parse().unwrap();
        let h = header(Some((IpAddr::V6(v6), 443)));
        assert_eq!(decode_header(&h, &[0; 8]), Some((IpAddr::V6(v6), 443)));
        let h = header(None);
        assert_eq!(&h[..4], &[b'M', b'V', 2, 0]);
        assert_eq!(
            decode_header(&h, &[0; 8]),
            None,
            "a connected-peer header names nobody"
        );
        assert_eq!(
            parse_tag(b"OK 0001abff00000009\n"),
            Some([0, 1, 0xab, 0xff, 0, 0, 0, 9])
        );
        for bad in [
            &b"OK\n"[..],
            b"OK 0001abff0000000\n",
            b"OK 0001ABFF00000009\n",
            b"NO x\n",
        ] {
            assert_eq!(parse_tag(bad), None);
        }
    }

    #[test]
    fn windows_addresses() {
        let mut ws = [0u8; 16];
        ws[0] = 2;
        ws[2..4].copy_from_slice(&443u16.to_be_bytes());
        ws[4..8].copy_from_slice(&[93, 184, 215, 14]);
        assert_eq!(
            ws_ip(&ws),
            Some((IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14)), 443))
        );
        let mut ws6 = [0u8; 28];
        ws6[0] = 23;
        ws6[2..4].copy_from_slice(&80u16.to_be_bytes());
        ws6[18] = 0xff;
        ws6[19] = 0xff;
        ws6[20..24].copy_from_slice(&[1, 1, 1, 1]);
        assert_eq!(
            ws_ip(&ws6),
            Some((IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 80))
        );
        // masking the local address
        vmm_mask(&mut ws);
        assert_eq!(&ws[4..8], &netns::VIRTUAL_V4);
        assert_eq!(&ws[2..4], &443u16.to_be_bytes());
        vmm_mask(&mut ws6);
        assert_eq!(&ws6[20..24], &netns::VIRTUAL_V4);
    }

    fn vmm_mask(b: &mut [u8]) {
        // SAFETY: a live buffer of its length.
        unsafe { vmm_net_mask_local(b.as_mut_ptr(), b.len() as u32) };
    }

    const TAG: Tag = *b"\x11\x22\x33\x44\x55\x66\x77\x88";

    /// A delivery header from the broker: the far address and the association's tag.
    fn delivery(to: (IpAddr, u16), tag: Tag) -> [u8; HDR_LEN] {
        let mut h = header(Some(to));
        h[24..32].copy_from_slice(&tag);
        h
    }

    fn fixup(
        scratch: &[u8; HDR_LEN],
        bufs: &mut [&mut [u8]],
        got: i64,
        from: &[u8],
    ) -> (i64, Vec<u8>, i32) {
        let iov: Vec<libc::iovec> = bufs
            .iter_mut()
            .map(|b| libc::iovec {
                iov_base: b.as_mut_ptr().cast(),
                iov_len: b.len(),
            })
            .collect();
        let mut name = [0u8; 128];
        let mut nl = name.len() as u32;
        let mut flags = 0;
        // SAFETY: live buffers of the sizes passed.
        let n = unsafe {
            super::fixup(
                Some(&TAG),
                scratch.as_ptr(),
                iov.as_ptr().cast(),
                iov.len() as u32,
                got,
                from.as_ptr(),
                from.len() as u32,
                name.as_mut_ptr(),
                &mut nl,
                &mut flags,
            )
        };
        (n, name[..nl as usize].to_vec(), flags)
    }

    #[test]
    fn recv_fixup_from_the_broker() {
        let s = delivery((IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53), TAG);
        let mut a = *b"payload!--------";
        let (n, name, flags) = fixup(&s, &mut [&mut a], (HDR_LEN + 8) as i64, &[0, 1]);
        assert_eq!(n, 8);
        assert_eq!(&a[..8], b"payload!");
        assert_eq!(name[1], libc::AF_INET as u8);
        assert_eq!(&name[2..4], &53u16.to_be_bytes());
        assert_eq!(&name[4..8], &[8, 8, 8, 8]);
        assert_eq!(flags, 0);
    }

    /// Review finding 11: an unnamed sender's datagram with a well-formed header but not the
    /// association's tag (another process of the environment, not the broker) is a local
    /// datagram: delivered whole, its "address" never taken for the far address.
    #[test]
    fn recv_fixup_takes_headers_only_with_the_tag() {
        let forged = delivery((IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53), *b"guessed!");
        let mut a = [0u8; 64];
        a[..8].copy_from_slice(b"payload!");
        let (n, name, _) = fixup(&forged, &mut [&mut a], (HDR_LEN + 8) as i64, &[0, 1]);
        assert_eq!(
            n,
            (HDR_LEN + 8) as i64,
            "the whole datagram, header included"
        );
        assert_eq!(&a[..HDR_LEN], &forged[..]);
        assert_eq!(&a[HDR_LEN..HDR_LEN + 8], b"payload!");
        assert_ne!(name.get(1), Some(&(libc::AF_INET as u8)));
        // the same with the right tag is a delivery
        let real = delivery((IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53), TAG);
        let mut a = *b"payload!";
        let (n, name, _) = fixup(&real, &mut [&mut a], (HDR_LEN + 8) as i64, &[0, 1]);
        assert_eq!(n, 8);
        assert_eq!(name[1], libc::AF_INET as u8);
        // no tag known (no association): nothing is a delivery
        let mut a = [0u8; 64];
        let iov = [libc::iovec {
            iov_base: a.as_mut_ptr().cast(),
            iov_len: a.len(),
        }];
        let (mut name, mut nl, mut fl) = ([0u8; 128], 128u32, 0i32);
        // SAFETY: live buffers of the sizes passed.
        let n = unsafe {
            super::fixup(
                None,
                real.as_ptr(),
                iov.as_ptr().cast(),
                1,
                (HDR_LEN + 8) as i64,
                [0u8, 1].as_ptr(),
                2,
                name.as_mut_ptr(),
                &mut nl,
                &mut fl,
            )
        };
        assert_eq!(n, (HDR_LEN + 8) as i64);
    }

    fn local_from() -> Vec<u8> {
        let mut f = vec![0u8; 20];
        f[0] = 20;
        f[1] = libc::AF_UNIX as u8;
        f[2..12].copy_from_slice(b"/x/lo/u4-9");
        f
    }

    #[test]
    fn recv_fixup_local_datagrams_one_and_many_buffers() {
        // a local datagram of HDR_LEN + 6 bytes: HDR_LEN in scratch, 6 in the buffer
        const N: usize = HDR_LEN + 6;
        let data: Vec<u8> = (0u8..N as u8).collect();
        let mut s = [0u8; HDR_LEN];
        s.copy_from_slice(&data[..HDR_LEN]);
        for split in [64usize, N, 10, 3] {
            let mut a = vec![0u8; split];
            let mut b = vec![0u8; 64 - split.min(64)];
            a[..6.min(split)].copy_from_slice(&data[HDR_LEN..HDR_LEN + 6.min(split)]);
            if split < 6 {
                b[..6 - split].copy_from_slice(&data[HDR_LEN + split..N]);
            }
            let (n, name, flags) = if b.is_empty() {
                fixup(&s, &mut [&mut a], N as i64, &local_from())
            } else {
                fixup(&s, &mut [&mut a, &mut b], N as i64, &local_from())
            };
            assert_eq!(n, N as i64, "split {split}");
            let flat: Vec<u8> = a.iter().chain(b.iter()).copied().collect();
            assert_eq!(&flat[..N], &data[..], "split {split}");
            assert_eq!(name, local_from());
            assert_eq!(flags, 0);
        }
        // a buffer smaller than the datagram: truncated, flagged
        let mut small = [0u8; 20];
        let (n, _, flags) = fixup(&s, &mut [&mut small], N as i64, &local_from());
        assert_eq!(n, 20);
        assert_eq!(&small[..], &data[..20]);
        assert_eq!(flags & libc::MSG_TRUNC, libc::MSG_TRUNC);
        // a short local datagram (under HDR_LEN bytes) arrives whole in scratch
        let mut s2 = [0u8; HDR_LEN];
        s2[..5].copy_from_slice(b"hello");
        let mut buf = [0u8; 16];
        let (n, _, _) = fixup(&s2, &mut [&mut buf], 5, &local_from());
        assert_eq!(n, 5);
        assert_eq!(&buf[..5], b"hello");
        // an unnamed sender without a valid header is a local datagram too
        let mut s3 = [0xeeu8; HDR_LEN];
        s3[0] = b'M';
        let mut buf = [0u8; 40];
        let (n, _, _) = fixup(&s3, &mut [&mut buf], HDR_LEN as i64, &[0, 1]);
        assert_eq!(n, HDR_LEN as i64);
        assert_eq!(&buf[..HDR_LEN], &s3[..]);
    }

    /// The fixup against a model of what the kernel does, over random datagram sizes and
    /// buffer splits (it writes into the app's buffers inside ntdll: no byte may land outside
    /// them or be lost).
    #[test]
    fn recv_fixup_matches_a_model() {
        let mut r: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |m: u64| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            r % m
        };
        for _ in 0..20_000 {
            let n = next(200) as usize;
            let data: Vec<u8> = (0..n).map(|i| (i * 7 + 3) as u8).collect();
            let parts = 1 + next(4) as usize;
            let mut bufs: Vec<Vec<u8>> =
                (0..parts).map(|_| vec![0xaa; next(80) as usize]).collect();
            let total: usize = bufs.iter().map(|b| b.len()).sum();
            // the kernel: scratch first, then the buffers in order
            let got = n.min(HDR_LEN + total);
            let mut s = [0u8; HDR_LEN];
            s[..got.min(HDR_LEN)].copy_from_slice(&data[..got.min(HDR_LEN)]);
            let mut k = HDR_LEN;
            for b in bufs.iter_mut() {
                for x in b.iter_mut() {
                    if k < got {
                        *x = data[k];
                        k += 1;
                    }
                }
            }
            let guard: Vec<Vec<u8>> = bufs.clone();
            let mut refs: Vec<&mut [u8]> = bufs.iter_mut().map(|b| b.as_mut_slice()).collect();
            let (ret, _, flags) = fixup(&s, &mut refs, got as i64, &local_from());
            let want = n.min(total);
            assert_eq!(ret as usize, want, "n {n} total {total}");
            let flat: Vec<u8> = bufs.iter().flatten().copied().collect();
            assert_eq!(&flat[..want], &data[..want], "n {n} parts {parts}");
            assert_eq!(
                flags & libc::MSG_TRUNC != 0,
                n > total,
                "n {n} total {total}"
            );
            for (b, g) in bufs.iter().zip(&guard) {
                assert_eq!(b.len(), g.len());
            }
        }
    }
}
