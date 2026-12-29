// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Socket option values with Windows' (and Linux's) semantics on Darwin sockets.
//!
//! ntdll's `do_getsockopt`/`do_setsockopt` (engine patch 0113 ("winsock")) ask here first, with the Unix
//! level and option they would pass to the host; [`NOT_HANDLED`] sends them on to the plain
//! system call. What changes, from Wine's conformance tests (ws2_32:sock `test_set_getsockopt`,
//! `test_sockopt_validity`, `test_ip_pktinfo`):
//!
//! - **Booleans read back as 0 or 1.** Darwin answers `SOL_SOCKET` booleans with the option's
//!   flag bit (`SO_BROADCAST` 0x20, `SO_KEEPALIVE` 8, `SO_OOBINLINE` 0x100) and `TCP_NODELAY`
//!   with 4. Asked with fewer than four bytes, Darwin truncates that value, so `SO_OOBINLINE`
//!   read into one byte was 0 while set. The option is read as an int and the answer is 0 or 1.
//! - **IPv4 options take a byte.** `IP_TOS`, `IP_TTL`, `IP_MULTICAST_TTL`, `IP_MULTICAST_LOOP` and
//!   the IPv4 booleans accept a value of 1-3 bytes on Windows and Linux (its first byte) and give
//!   back one byte when asked with fewer than four and the value fits; Darwin refuses lengths
//!   other than 1 (some options) or 4 with `EINVAL`. `IP_MULTICAST_LOOP` set to 0x100 is on
//!   (Darwin casts it to a byte: off).
//! - **IPv6 and TCP options take more than an int.** Windows and Linux read the first int of a
//!   longer value (`setsockopt(..., &u64, 8)`); Darwin's IPv6 options refuse it.
//! - **`TCP_KEEPCNT` above 255** is `WSAEINVAL` on Windows; Darwin takes it.
//! - **`IP_UNICAST_IF` / `IPV6_UNICAST_IF`** are Darwin's `IP_BOUND_IF` / `IPV6_BOUND_IF` (ntdll
//!   passes those). The IPv4 index is in network byte order on Windows, in host order on Darwin.
//! - **`IPV6_MULTICAST_IF` 0** (the default interface) is refused by Darwin; when the socket has
//!   no interface set it already is the default, so that is a success.

/// The caller makes the plain system call.
pub const NOT_HANDLED: i32 = -2;

// Darwin's values (<sys/socket.h>, <netinet/in.h>, <netinet/tcp.h>, <netinet6/in6.h> with
// __APPLE_USE_RFC_3542, as Wine is built). Checked on the host by the tests below.
pub const SOL_SOCKET: i32 = 0xffff;
pub const IPPROTO_IP: i32 = 0;
pub const IPPROTO_TCP: i32 = 6;
pub const IPPROTO_IPV6: i32 = 41;

pub const SO_DEBUG: i32 = 0x1;
pub const SO_ACCEPTCONN: i32 = 0x2;
pub const SO_REUSEADDR: i32 = 0x4;
pub const SO_KEEPALIVE: i32 = 0x8;
pub const SO_DONTROUTE: i32 = 0x10;
pub const SO_BROADCAST: i32 = 0x20;
pub const SO_OOBINLINE: i32 = 0x100;
pub const SO_REUSEPORT: i32 = 0x200;

pub const TCP_NODELAY: i32 = 0x1;
pub const TCP_KEEPALIVE: i32 = 0x10;
pub const TCP_KEEPINTVL: i32 = 0x101;
pub const TCP_KEEPCNT: i32 = 0x102;

pub const IP_HDRINCL: i32 = 2;
pub const IP_TOS: i32 = 3;
pub const IP_TTL: i32 = 4;
pub const IP_RECVDSTADDR: i32 = 7;
pub const IP_MULTICAST_TTL: i32 = 10;
pub const IP_MULTICAST_LOOP: i32 = 11;
pub const IP_RECVTTL: i32 = 24;
pub const IP_BOUND_IF: i32 = 25;
pub const IP_PKTINFO: i32 = 26;
pub const IP_RECVTOS: i32 = 27;
pub const IP_DONTFRAG: i32 = 28;

pub const IPV6_UNICAST_HOPS: i32 = 4;
pub const IPV6_MULTICAST_IF: i32 = 9;
pub const IPV6_MULTICAST_HOPS: i32 = 10;
pub const IPV6_MULTICAST_LOOP: i32 = 11;
pub const IPV6_V6ONLY: i32 = 27;
pub const IPV6_RECVTCLASS: i32 = 35;
pub const IPV6_TCLASS: i32 = 36;
pub const IPV6_RECVHOPLIMIT: i32 = 37;
pub const IPV6_RECVPKTINFO: i32 = 61;
pub const IPV6_DONTFRAG: i32 = 62;
pub const IPV6_BOUND_IF: i32 = 125;

const EINVAL: i32 = 22;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A boolean: set from the first int, read back as 0 or 1.
    Bool,
    /// An IPv4 int option Windows and Linux take as a byte when given fewer than four bytes and
    /// give back as one byte when asked with fewer than four (the value fitting); `boolean`
    /// options are stored and read as 0 or 1.
    IpByte { boolean: bool },
    /// An int that Darwin wants as exactly four bytes; `max` bounds it (`TCP_KEEPCNT`).
    Int { max: u32 },
    /// `IP_BOUND_IF` standing for Windows' `IP_UNICAST_IF`: network byte order outside.
    BoundIf4,
    /// `IPV6_MULTICAST_IF`: 0 on a socket without an interface is accepted.
    MulticastIf6,
}

/// The option's kind, or None for options left to the system call (structures, addresses).
pub fn kind(level: i32, opt: i32) -> Option<Kind> {
    const NO_MAX: Kind = Kind::Int { max: u32::MAX };
    match level {
        SOL_SOCKET => match opt {
            SO_DEBUG | SO_ACCEPTCONN | SO_REUSEADDR | SO_KEEPALIVE | SO_DONTROUTE
            | SO_BROADCAST | SO_OOBINLINE | SO_REUSEPORT => Some(Kind::Bool),
            _ => None,
        },
        IPPROTO_TCP => match opt {
            TCP_NODELAY => Some(Kind::Bool),
            TCP_KEEPALIVE | TCP_KEEPINTVL => Some(NO_MAX),
            TCP_KEEPCNT => Some(Kind::Int { max: 255 }),
            _ => None,
        },
        IPPROTO_IP => match opt {
            IP_TOS | IP_TTL | IP_MULTICAST_TTL => Some(Kind::IpByte { boolean: false }),
            IP_MULTICAST_LOOP | IP_PKTINFO | IP_RECVTTL | IP_RECVTOS | IP_HDRINCL | IP_DONTFRAG
            | IP_RECVDSTADDR => Some(Kind::IpByte { boolean: true }),
            IP_BOUND_IF => Some(Kind::BoundIf4),
            _ => None,
        },
        IPPROTO_IPV6 => match opt {
            IPV6_UNICAST_HOPS | IPV6_MULTICAST_HOPS | IPV6_TCLASS | IPV6_BOUND_IF => Some(NO_MAX),
            IPV6_MULTICAST_LOOP | IPV6_V6ONLY | IPV6_RECVTCLASS | IPV6_RECVHOPLIMIT
            | IPV6_RECVPKTINFO | IPV6_DONTFRAG => Some(Kind::Bool),
            IPV6_MULTICAST_IF => Some(Kind::MulticastIf6),
            _ => None,
        },
        _ => None,
    }
}

/// Little-endian value of up to four bytes (Windows and the hosts are little-endian).
fn le(bytes: &[u8]) -> u32 {
    let mut b = [0u8; 4];
    let n = bytes.len().min(4);
    b[..n].copy_from_slice(&bytes[..n]);
    u32::from_le_bytes(b)
}

/// The int to pass to `setsockopt` (always four bytes) for a Windows value, `Err(errno)` when
/// Windows refuses it, or `Ok(None)` when the system call should see the value as given.
pub fn set_value(k: Kind, val: &[u8]) -> Result<Option<i32>, i32> {
    let n = val.len();
    if n == 0 {
        return Ok(None);
    }
    let v = match k {
        Kind::Bool => le(val),
        Kind::IpByte { boolean } => {
            let v = if n >= 4 { le(val) } else { val[0] as u32 };
            if boolean { (v != 0) as u32 } else { v }
        }
        Kind::Int { max } => {
            if n < 4 {
                return Ok(None);
            }
            let v = le(val);
            if v > max {
                return Err(EINVAL);
            }
            v
        }
        Kind::BoundIf4 => {
            if n < 4 {
                return Ok(None);
            }
            u32::from_be_bytes([val[0], val[1], val[2], val[3]])
        }
        Kind::MulticastIf6 => {
            if n < 4 {
                return Ok(None);
            }
            le(val)
        }
    };
    Ok(Some(v as i32))
}

/// The bytes Windows gives back for the host's value `raw` read with an int, asked with
/// `out_size` (> 0) bytes: (value bytes, length).
pub fn get_value(k: Kind, raw: u32, out_size: u32) -> ([u8; 4], u32) {
    let fit = out_size.min(4);
    match k {
        Kind::Bool => (((raw != 0) as u32).to_le_bytes(), fit),
        Kind::IpByte { boolean } => {
            let v = if boolean { (raw != 0) as u32 } else { raw };
            if out_size < 4 && v <= 255 {
                (v.to_le_bytes(), 1)
            } else {
                (v.to_le_bytes(), fit)
            }
        }
        Kind::BoundIf4 => (raw.to_be_bytes(), fit),
        Kind::Int { .. } | Kind::MulticastIf6 => (raw.to_le_bytes(), fit),
    }
}

fn errno() -> i32 {
    crate::host::errno()
}

fn host_get(fd: i32, level: i32, opt: i32) -> Result<u32, i32> {
    let mut raw = [0u8; 4];
    let mut len: libc::socklen_t = 4;
    // SAFETY: `raw` is a live 4-byte local and `len` holds 4.
    let r = unsafe { libc::getsockopt(fd, level, opt, raw.as_mut_ptr().cast(), &mut len) };
    if r != 0 {
        return Err(errno());
    }
    Ok(le(&raw[..(len as usize).min(4)]))
}

/// `getsockopt` with Windows' value semantics: 0 with the value in `out` and its length in
/// `*len`, an errno, or [`NOT_HANDLED`].
///
/// # Safety
/// `out` is writable for `out_size` bytes; `len` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sock_getopt(
    fd: i32,
    level: i32,
    opt: i32,
    out: *mut u8,
    out_size: u32,
    len: *mut u32,
) -> i32 {
    if out.is_null() || len.is_null() || out_size == 0 || !super::enabled() {
        return NOT_HANDLED;
    }
    let Some(k) = kind(level, opt) else {
        return NOT_HANDLED;
    };
    let raw = match host_get(fd, level, opt) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (bytes, n) = get_value(k, raw, out_size);
    // SAFETY: `out` and `len` are non-null (checked above); n <= out_size.min(4), so the copy stays
    // inside both the 4-byte `bytes` and the caller's `out_size` bytes (this fn's contract).
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), out, n as usize);
        *len = n;
    }
    0
}

/// `setsockopt` with Windows' value semantics: 0, an errno, or [`NOT_HANDLED`].
///
/// # Safety
/// `val` is readable for `size` bytes (or null with `size` 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sock_setopt(
    fd: i32,
    level: i32,
    opt: i32,
    val: *const u8,
    size: u32,
) -> i32 {
    if val.is_null() || size == 0 || !super::enabled() {
        return NOT_HANDLED;
    }
    let Some(k) = kind(level, opt) else {
        return NOT_HANDLED;
    };
    // only the first int matters (Windows and Linux ignore the rest of a longer value)
    // SAFETY: `val` is non-null and `size` > 0 (checked above); it is readable for `size` bytes per
    // this fn's contract and we read at most 4 of them.
    let bytes = unsafe { core::slice::from_raw_parts(val, (size as usize).min(4)) };
    let v = match set_value(k, bytes) {
        Ok(Some(v)) => v,
        Ok(None) => return NOT_HANDLED,
        Err(e) => return e,
    };
    // SAFETY: `v` is a live i32 and the length passed is its size, 4.
    let r = unsafe { libc::setsockopt(fd, level, opt, (&v as *const i32).cast(), 4) };
    if r == 0 {
        return 0;
    }
    let e = errno();
    if k == Kind::MulticastIf6 && v == 0 && e == EINVAL && host_get(fd, level, opt) == Ok(0) {
        return 0; // already the default interface
    }
    e
}

// --- Loopback-namespace sockets ---------------------------------------------------
//
// With `VMMATE_NETNS=1` an IP socket is an AF_UNIX socket (engine patch 0034), which has no IP or TCP
// layer: Darwin refuses every `IPPROTO_IP`/`IPPROTO_IPV6`/`IPPROTO_TCP` option on it, and ntdll used to
// answer those with success and zeros, so `TCP_NODELAY`, keep-alive times, `IP_TTL`, `IP_DONTFRAG` or
// `IPV6_V6ONLY` read back 0 whatever was set (ws2_32:sock test_set_getsockopt, test_sockopt_validity,
// test_ipv6only). The wineserver now keeps each namespace socket's values (server/sock.c `vmm_opts`), and
// these functions give them the semantics an IP socket of the same family and type has here: the options
// Darwin accepts on it, its defaults, its range checks, then Windows' value conversions above, so a
// namespace socket answers like the TCP or UDP socket it stands for.

const ENOPROTOOPT: i32 = 42;
const EOPNOTSUPP: i32 = 102;

/// Darwin's default for an option on a fresh IP socket of this family (`v6`) and type (`stream`),
/// or the errno its `getsockopt`/`setsockopt` gives (measured on macOS 27, both families and types).
pub fn darwin_default(v6: bool, stream: bool, level: i32, opt: i32) -> Result<u32, i32> {
    let d = |v: i32| Ok(v as u32);
    match level {
        IPPROTO_TCP if !stream => Err(EINVAL),
        IPPROTO_TCP => match opt {
            TCP_NODELAY => d(0),
            TCP_KEEPALIVE => d(7200),
            TCP_KEEPINTVL => d(75),
            TCP_KEEPCNT => d(8),
            _ => Err(ENOPROTOOPT),
        },
        IPPROTO_IP if v6 => Err(EINVAL),
        IPPROTO_IP => match opt {
            IP_HDRINCL => Err(ENOPROTOOPT),
            IP_MULTICAST_TTL | IP_MULTICAST_LOOP if stream => Err(EOPNOTSUPP),
            IP_MULTICAST_TTL | IP_MULTICAST_LOOP => d(1),
            IP_TTL => d(64),
            IP_TOS | IP_RECVDSTADDR | IP_RECVTTL | IP_BOUND_IF | IP_PKTINFO | IP_RECVTOS
            | IP_DONTFRAG => d(0),
            _ => Err(ENOPROTOOPT),
        },
        IPPROTO_IPV6 if !v6 => Err(EINVAL),
        IPPROTO_IPV6 => match opt {
            IPV6_MULTICAST_IF | IPV6_MULTICAST_HOPS | IPV6_MULTICAST_LOOP if stream => {
                Err(EOPNOTSUPP)
            }
            IPV6_UNICAST_HOPS => d(-1),
            IPV6_MULTICAST_HOPS | IPV6_MULTICAST_LOOP => d(1),
            IPV6_MULTICAST_IF | IPV6_V6ONLY | IPV6_RECVTCLASS | IPV6_TCLASS | IPV6_RECVHOPLIMIT
            | IPV6_RECVPKTINFO | IPV6_DONTFRAG | IPV6_BOUND_IF => d(0),
            _ => Err(ENOPROTOOPT),
        },
        _ => Err(ENOPROTOOPT),
    }
}

/// Darwin's range check for the int a `setsockopt` passes (after [`set_value`]): Ok(the value it
/// stores) or the errno.
pub fn darwin_store(k: Kind, level: i32, opt: i32, v: i32) -> Result<u32, i32> {
    let byte = |v: i32| {
        if (-1..=255).contains(&v) {
            Ok(v as u8 as u32)
        } else {
            Err(EINVAL)
        }
    };
    match (level, opt) {
        (IPPROTO_IP, IP_TTL) | (IPPROTO_IP, IP_TOS) => byte(v),
        (IPPROTO_IP, IP_MULTICAST_TTL) if (0..=255).contains(&v) => Ok(v as u32),
        (IPPROTO_IP, IP_MULTICAST_TTL) => Err(EINVAL),
        (IPPROTO_IPV6, IPV6_UNICAST_HOPS)
        | (IPPROTO_IPV6, IPV6_MULTICAST_HOPS)
        | (IPPROTO_IPV6, IPV6_TCLASS) => {
            if (-1..=255).contains(&v) {
                Ok(v as u32)
            } else {
                Err(EINVAL)
            }
        }
        (IPPROTO_TCP, TCP_KEEPALIVE)
        | (IPPROTO_TCP, TCP_KEEPINTVL)
        | (IPPROTO_TCP, TCP_KEEPCNT)
            if v < 0 =>
        {
            Err(EINVAL)
        }
        _ => match k {
            Kind::Bool | Kind::IpByte { boolean: true } => Ok((v != 0) as u32),
            _ => Ok(v as u32),
        },
    }
}

/// `getsockopt` on a namespace socket (`v6`, `stream`: the Windows family and type) whose stored value
/// is `stored` when `found`: 0 with the value in `out` and its length in `*len`, an errno, or
/// [`NOT_HANDLED`] (options that are not ints: ntdll keeps its answer).
///
/// # Safety
/// `out` is writable for `out_size` bytes; `len` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sock_ns_getopt(
    v6: i32,
    stream: i32,
    level: i32,
    opt: i32,
    found: i32,
    stored: u32,
    out: *mut u8,
    out_size: u32,
    len: *mut u32,
) -> i32 {
    if out.is_null() || len.is_null() || out_size == 0 {
        return NOT_HANDLED;
    }
    let Some(k) = kind(level, opt) else {
        return NOT_HANDLED;
    };
    let raw = match darwin_default(v6 != 0, stream != 0, level, opt) {
        Ok(d) => {
            if found != 0 {
                stored
            } else {
                d
            }
        }
        Err(e) => return e,
    };
    let (bytes, n) = get_value(k, raw, out_size);
    // SAFETY: `out` and `len` are non-null (checked above); n <= out_size.min(4), so the copy stays
    // inside both the 4-byte `bytes` and the caller's `out_size` bytes (this fn's contract).
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), out, n as usize);
        *len = n;
    }
    0
}

/// `setsockopt` on a namespace socket: 0 with the value to store in `*store`, an errno, or
/// [`NOT_HANDLED`] (options that are not ints).
///
/// # Safety
/// `val` is readable for `size` bytes (or null with `size` 0); `store` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sock_ns_setopt(
    v6: i32,
    stream: i32,
    level: i32,
    opt: i32,
    val: *const u8,
    size: u32,
    store: *mut u32,
) -> i32 {
    if store.is_null() || (val.is_null() && size != 0) {
        return NOT_HANDLED;
    }
    let Some(k) = kind(level, opt) else {
        return NOT_HANDLED;
    };
    if let Err(e) = darwin_default(v6 != 0, stream != 0, level, opt) {
        return e;
    }
    let bytes: &[u8] = if size == 0 {
        &[]
    } else {
        // SAFETY: `size` > 0 here, so `val` is non-null (checked above) and readable for `size`
        // bytes per this fn's contract; we read at most 4 of them.
        unsafe { core::slice::from_raw_parts(val, (size as usize).min(4)) }
    };
    let v = match set_value(k, bytes) {
        Ok(Some(v)) => v,
        Ok(None) => return EINVAL, // Darwin wants the int: shorter values are refused
        Err(e) => return e,
    };
    match darwin_store(k, level, opt, v) {
        Ok(s) => {
            // SAFETY: `store` is non-null (checked above) and writable per this fn's contract.
            unsafe { *store = s };
            0
        }
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The namespace semantics answer like the host's IP sockets (the table above was measured).
    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "the table was measured on Darwin's IP sockets: Mac only"
    )]
    fn namespace_matches_host_sockets() {
        let opts: &[(i32, i32)] = &[
            (IPPROTO_TCP, TCP_NODELAY),
            (IPPROTO_TCP, TCP_KEEPALIVE),
            (IPPROTO_TCP, TCP_KEEPINTVL),
            (IPPROTO_TCP, TCP_KEEPCNT),
            (IPPROTO_IP, IP_TOS),
            (IPPROTO_IP, IP_TTL),
            (IPPROTO_IP, IP_RECVDSTADDR),
            (IPPROTO_IP, IP_MULTICAST_TTL),
            (IPPROTO_IP, IP_MULTICAST_LOOP),
            (IPPROTO_IP, IP_RECVTTL),
            (IPPROTO_IP, IP_BOUND_IF),
            (IPPROTO_IP, IP_PKTINFO),
            (IPPROTO_IP, IP_RECVTOS),
            (IPPROTO_IP, IP_DONTFRAG),
            (IPPROTO_IP, IP_HDRINCL),
            (IPPROTO_IPV6, IPV6_UNICAST_HOPS),
            (IPPROTO_IPV6, IPV6_MULTICAST_IF),
            (IPPROTO_IPV6, IPV6_MULTICAST_HOPS),
            (IPPROTO_IPV6, IPV6_MULTICAST_LOOP),
            (IPPROTO_IPV6, IPV6_V6ONLY),
            (IPPROTO_IPV6, IPV6_RECVTCLASS),
            (IPPROTO_IPV6, IPV6_TCLASS),
            (IPPROTO_IPV6, IPV6_RECVHOPLIMIT),
            (IPPROTO_IPV6, IPV6_RECVPKTINFO),
            (IPPROTO_IPV6, IPV6_DONTFRAG),
            (IPPROTO_IPV6, IPV6_BOUND_IF),
        ];
        for (af, v6) in [(libc::AF_INET, false), (libc::AF_INET6, true)] {
            for (ty, stream) in [(libc::SOCK_STREAM, true), (libc::SOCK_DGRAM, false)] {
                for &(level, opt) in opts {
                    // SAFETY: socket() takes no pointers.
                    let s = unsafe { libc::socket(af, ty, 0) };
                    assert!(s >= 0);
                    let host = host_get(s, level, opt);
                    // SAFETY: closes the socket this test opened.
                    unsafe { libc::close(s) };
                    let ns = darwin_default(v6, stream, level, opt);
                    let host = host.map_err(|e| {
                        if e == libc::ENOPROTOOPT {
                            ENOPROTOOPT
                        } else {
                            e
                        }
                    });
                    assert_eq!(ns, host, "af {af} type {ty} level {level} opt {opt}");
                }
            }
        }
    }

    #[test]
    fn namespace_set_get() {
        let mut st = 0u32;
        let one = 1u32.to_le_bytes();
        // SAFETY: every value pointer is a live local of at least the size passed; `st` is a live
        // u32.
        unsafe {
            assert_eq!(
                vmm_sock_ns_setopt(0, 1, IPPROTO_TCP, TCP_NODELAY, one.as_ptr(), 4, &mut st),
                0
            );
            assert_eq!(st, 1);
            assert_eq!(
                vmm_sock_ns_setopt(0, 0, IPPROTO_TCP, TCP_NODELAY, one.as_ptr(), 4, &mut st),
                EINVAL
            );
            assert_eq!(
                vmm_sock_ns_setopt(
                    0,
                    1,
                    IPPROTO_TCP,
                    TCP_KEEPCNT,
                    0x100u32.to_le_bytes().as_ptr(),
                    4,
                    &mut st
                ),
                EINVAL
            );
            assert_eq!(
                vmm_sock_ns_setopt(
                    0,
                    0,
                    IPPROTO_IP,
                    IP_TTL,
                    0x100u32.to_le_bytes().as_ptr(),
                    4,
                    &mut st
                ),
                EINVAL
            );
            assert_eq!(
                vmm_sock_ns_setopt(0, 0, IPPROTO_IP, IP_TTL, [0x21].as_ptr(), 1, &mut st),
                0
            );
            assert_eq!(st, 0x21);
            assert_eq!(
                vmm_sock_ns_setopt(0, 1, IPPROTO_IP, IP_MULTICAST_TTL, one.as_ptr(), 4, &mut st),
                EOPNOTSUPP
            );
            assert_eq!(
                vmm_sock_ns_setopt(1, 0, IPPROTO_IP, IP_TTL, one.as_ptr(), 4, &mut st),
                EINVAL
            );
            let mut out = [0xeeu8; 8];
            let mut len = 0u32;
            assert_eq!(
                vmm_sock_ns_getopt(
                    0,
                    0,
                    IPPROTO_IP,
                    IP_TTL,
                    0,
                    0,
                    out.as_mut_ptr(),
                    4,
                    &mut len
                ),
                0
            );
            assert_eq!(
                (u32::from_le_bytes([out[0], out[1], out[2], out[3]]), len),
                (64, 4)
            );
            assert_eq!(
                vmm_sock_ns_getopt(
                    0,
                    0,
                    IPPROTO_IP,
                    IP_TTL,
                    1,
                    0x21,
                    out.as_mut_ptr(),
                    2,
                    &mut len
                ),
                0
            );
            assert_eq!((out[0], len), (0x21, 1));
            assert_eq!(
                vmm_sock_ns_getopt(
                    1,
                    1,
                    IPPROTO_IPV6,
                    IPV6_V6ONLY,
                    1,
                    1,
                    out.as_mut_ptr(),
                    4,
                    &mut len
                ),
                0
            );
            assert_eq!(out[0], 1);
            // structures stay with ntdll
            assert_eq!(
                vmm_sock_ns_getopt(0, 1, IPPROTO_IP, 1, 0, 0, out.as_mut_ptr(), 4, &mut len),
                NOT_HANDLED
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn darwin_values() {
        assert_eq!(SOL_SOCKET, libc::SOL_SOCKET);
        assert_eq!(SO_BROADCAST, libc::SO_BROADCAST);
        assert_eq!(SO_OOBINLINE, libc::SO_OOBINLINE);
        assert_eq!(SO_KEEPALIVE, libc::SO_KEEPALIVE);
        assert_eq!(TCP_NODELAY, libc::TCP_NODELAY);
        assert_eq!(TCP_KEEPALIVE, libc::TCP_KEEPALIVE);
        assert_eq!(TCP_KEEPINTVL, libc::TCP_KEEPINTVL);
        assert_eq!(TCP_KEEPCNT, libc::TCP_KEEPCNT);
        assert_eq!(IP_TOS, libc::IP_TOS);
        assert_eq!(IP_TTL, libc::IP_TTL);
        assert_eq!(IP_MULTICAST_TTL, libc::IP_MULTICAST_TTL);
        assert_eq!(IP_MULTICAST_LOOP, libc::IP_MULTICAST_LOOP);
        assert_eq!(IP_RECVTOS, libc::IP_RECVTOS);
        assert_eq!(IP_PKTINFO, libc::IP_PKTINFO);
        assert_eq!(IP_BOUND_IF, libc::IP_BOUND_IF);
        assert_eq!(IPV6_V6ONLY, libc::IPV6_V6ONLY);
        assert_eq!(IPV6_MULTICAST_IF, libc::IPV6_MULTICAST_IF);
        assert_eq!(IPV6_RECVTCLASS, libc::IPV6_RECVTCLASS);
        assert_eq!(IPV6_BOUND_IF, libc::IPV6_BOUND_IF);
        assert_eq!(IPV6_RECVPKTINFO, libc::IPV6_RECVPKTINFO);
        assert_eq!(IPV6_DONTFRAG, libc::IPV6_DONTFRAG);
    }

    #[test]
    fn set_values() {
        let ib = Kind::IpByte { boolean: false };
        let ibb = Kind::IpByte { boolean: true };
        assert_eq!(set_value(ib, &[0x0b, 0xff]), Ok(Some(0x0b))); // IP_MULTICAST_TTL len 2
        assert_eq!(set_value(ib, &[0x0c, 0, 0xff]), Ok(Some(0x0c)));
        assert_eq!(set_value(ib, &[0x0d, 0, 0, 0]), Ok(Some(0x0d)));
        assert_eq!(set_value(ibb, &[0, 1, 0, 0]), Ok(Some(1))); // IP_MULTICAST_LOOP 0x100
        assert_eq!(set_value(ibb, &[0]), Ok(Some(0)));
        assert_eq!(set_value(Kind::Bool, &[1, 0, 0, 0]), Ok(Some(1)));
        assert_eq!(
            set_value(Kind::Int { max: 255 }, &[0, 1, 0, 0]),
            Err(EINVAL)
        );
        assert_eq!(
            set_value(Kind::Int { max: 255 }, &[5, 0, 0, 0]),
            Ok(Some(5))
        );
        assert_eq!(set_value(Kind::Int { max: u32::MAX }, &[1, 0]), Ok(None));
        assert_eq!(set_value(Kind::BoundIf4, &[0, 0, 0, 3]), Ok(Some(3)));
        assert_eq!(set_value(Kind::Bool, &[]), Ok(None));
    }

    #[test]
    fn get_values() {
        assert_eq!(get_value(Kind::Bool, 0x20, 4), ([1, 0, 0, 0], 4));
        assert_eq!(get_value(Kind::Bool, 0x100, 1), ([1, 0, 0, 0], 1));
        assert_eq!(get_value(Kind::Bool, 0, 2), ([0, 0, 0, 0], 2));
        assert_eq!(
            get_value(Kind::IpByte { boolean: false }, 64, 2),
            ([64, 0, 0, 0], 1)
        );
        assert_eq!(
            get_value(Kind::IpByte { boolean: false }, 64, 8),
            ([64, 0, 0, 0], 4)
        );
        assert_eq!(
            get_value(Kind::IpByte { boolean: true }, 0x80, 4),
            ([1, 0, 0, 0], 4)
        );
        assert_eq!(get_value(Kind::BoundIf4, 3, 4), ([0, 0, 0, 3], 4));
    }

    fn sock(af: i32, ty: i32) -> i32 {
        // SAFETY: socket() takes no pointers.
        let s = unsafe { libc::socket(af, ty, 0) };
        assert!(s >= 0);
        s
    }

    unsafe fn get(fd: i32, level: i32, opt: i32, size: u32) -> (i32, u32, u32) {
        let mut out = [0xeeu8; 8];
        let mut len = 0u32;
        // SAFETY: `out` is a live 8-byte local (callers pass size <= 8) and `len` a live u32.
        let r = unsafe { vmm_sock_getopt(fd, level, opt, out.as_mut_ptr(), size, &mut len) };
        (r, u32::from_le_bytes([out[0], out[1], out[2], out[3]]), len)
    }

    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "Darwin's option numbers against the host: Mac only"
    )]
    fn host_round_trips() {
        super::super::force(true);
        // SAFETY: value pointers are live locals or literals of at least the size passed; `get`
        // writes into its own 8-byte buffer; the sockets are this test's own.
        unsafe {
            let u = sock(libc::AF_INET, libc::SOCK_DGRAM);
            let one = 1u32.to_le_bytes();
            assert_eq!(
                vmm_sock_setopt(u, SOL_SOCKET, SO_BROADCAST, one.as_ptr(), 4),
                0
            );
            assert_eq!(get(u, SOL_SOCKET, SO_BROADCAST, 4), (0, 1, 4));
            // IP_MULTICAST_TTL with two bytes, read back with two (one byte) and four
            assert_eq!(
                vmm_sock_setopt(u, IPPROTO_IP, IP_MULTICAST_TTL, [0x0b, 0xff].as_ptr(), 2),
                0
            );
            assert_eq!(get(u, IPPROTO_IP, IP_MULTICAST_TTL, 2), (0, 0xeeee_ee0b, 1));
            assert_eq!(get(u, IPPROTO_IP, IP_MULTICAST_TTL, 4), (0, 0x0b, 4));
            let big = 0x100u32.to_le_bytes();
            assert_eq!(
                vmm_sock_setopt(u, IPPROTO_IP, IP_MULTICAST_LOOP, big.as_ptr(), 4),
                0
            );
            assert_eq!(get(u, IPPROTO_IP, IP_MULTICAST_LOOP, 4), (0, 1, 4));
            assert_eq!(
                vmm_sock_setopt(u, IPPROTO_IP, IP_TTL, [0x21].as_ptr(), 1),
                0
            );
            assert_eq!(get(u, IPPROTO_IP, IP_TTL, 4), (0, 0x21, 4));
            // IP_UNICAST_IF as IP_BOUND_IF: 0 round trips
            assert_eq!(get(u, IPPROTO_IP, IP_BOUND_IF, 4), (0, 0, 4));
            assert_eq!(
                vmm_sock_setopt(u, IPPROTO_IP, IP_BOUND_IF, [0u8; 4].as_ptr(), 4),
                0
            );
            libc::close(u);

            let u6 = sock(libc::AF_INET6, libc::SOCK_DGRAM);
            let v64 = 0xffff_ffff_0000_0001u64.to_le_bytes();
            assert_eq!(
                vmm_sock_setopt(u6, IPPROTO_IPV6, IPV6_RECVHOPLIMIT, v64.as_ptr(), 8),
                0
            );
            assert_eq!(get(u6, IPPROTO_IPV6, IPV6_RECVHOPLIMIT, 8), (0, 1, 4));
            assert_eq!(
                vmm_sock_setopt(u6, IPPROTO_IPV6, IPV6_MULTICAST_IF, [0u8; 4].as_ptr(), 4),
                0
            );
            libc::close(u6);

            let t = sock(libc::AF_INET, libc::SOCK_STREAM);
            assert_eq!(
                vmm_sock_setopt(t, IPPROTO_TCP, TCP_NODELAY, one.as_ptr(), 4),
                0
            );
            assert_eq!(get(t, IPPROTO_TCP, TCP_NODELAY, 4), (0, 1, 4));
            assert_eq!(
                vmm_sock_setopt(t, IPPROTO_TCP, TCP_KEEPCNT, big.as_ptr(), 4),
                EINVAL
            );
            assert_eq!(
                vmm_sock_setopt(t, SOL_SOCKET, SO_OOBINLINE, one.as_ptr(), 4),
                0
            );
            assert_eq!(get(t, SOL_SOCKET, SO_OOBINLINE, 1), (0, 0xeeee_ee01, 1));
            // structures stay with the system call
            assert_eq!(get(t, SOL_SOCKET, libc::SO_LINGER, 8).0, NOT_HANDLED);
            libc::close(t);
        }
    }
}
