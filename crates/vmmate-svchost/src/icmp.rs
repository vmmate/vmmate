// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - include/wine/nsi.h
//   Copyright 2021 Huw Davies
// - dlls/nsiproxy.sys/nsiproxy_private.h
//   Copyright 2021 Huw Davies
// - dlls/nsiproxy.sys/device.c
//   Copyright 2021 Huw Davies
// - dlls/nsiproxy.sys/icmp_echo.c
//   Copyright 2021 Huw Davies
//! ICMP echo (`IcmpSendEcho*`, `Icmp6SendEcho2`) on `\Device\Nsi`, answered from the
//! sandbox's network instead of a host socket.
//!
//! iphlpapi sends Wine's private IOCTL_NSIPROXY_WINE_ICMP_ECHO (`struct
//! nsiproxy_icmp_echo`, include/wine/nsi.h) and expects Wine's nsiproxy behaviour: the
//! request is validated synchronously (bad buffers, a wildcard destination, a source
//! address the machine does not own) and otherwise always completes *later* (an event
//! or APC caller sees ERROR_IO_PENDING), with an ICMP_ECHO_REPLY{,32} or ICMPV6_ECHO_REPLY
//! in the output buffer and `IoStatus.Information` = its length.
//!
//! Wine's nsiproxy opens a raw or datagram ICMP socket. A VMMate environment has no IP
//! at all (the sandbox profile allows Unix sockets in the server directory only; an
//! app's loopback traffic uses a namespace of Unix sockets), so a host ICMP socket
//! would be denied, and if it were allowed it would reach the Mac's network, which the
//! policy forbids. The environment's network is the loopback interface of [`NetView`];
//! an echo is answered the way that network would:
//! - to a loopback address (127.0.0.0/8, ::1) or an address of the view: an immediate
//!   reply from that address carrying the request's data (TTL 128, Windows' default);
//! - to any other address: no route leaves the sandbox, so no reply comes and the
//!   request ends with IP_REQ_TIMED_OUT after the caller's timeout (a host that is
//!   down, as ping shows it).
//!
//! The reply layout and its failure rules are Wine's (dlls/nsiproxy.sys/icmp_echo.c):
//! data that does not fit the caller's reply buffer gives IP_GENERAL_FAILURE, an IPv6
//! echo with hop limit 0 gives IP_GENERAL_FAILURE.

use crate::devproto::{Le, Outcome, Put, STATUS_INVALID_PARAMETER, STATUS_SUCCESS};
use crate::nsi::NetView;

pub const STATUS_INVALID_ADDRESS_COMPONENT: u32 = 0xC000_0207;
pub const STATUS_INVALID_ADDRESS_WILDCARD: u32 = 0xC000_0208;

const AF_INET: u16 = 2;
const AF_INET6: u16 = 23;

const IP_SUCCESS: u32 = 0;
const IP_REQ_TIMED_OUT: u32 = 11010;
const IP_GENERAL_FAILURE: u32 = 11050;

/// TTL of a reply from this machine (Windows' DefaultTTL).
const REPLY_TTL: u8 = 128;

/// offsetof(struct nsiproxy_icmp_echo, data): src (28), dst (28), user_reply_ptr (8),
/// bits, ttl, tos, flags, opt_size, req_size, timeout, hop_limit.
const HDR: usize = 84;
const OFF_SRC: usize = 0;
const OFF_DST: usize = 28;
const OFF_USER_REPLY: usize = 56;
const OFF_BITS: usize = 64;
const OFF_OPT_SIZE: usize = 68;
const OFF_REQ_SIZE: usize = 72;
const OFF_TIMEOUT: usize = 76;
const OFF_HOP_LIMIT: usize = 80;

/// sizeof(struct icmp_echo_reply_32 / _64) (nsiproxy_private.h) and ICMPV6_ECHO_REPLY.
const REPLY32: usize = 28;
const REPLY64: usize = 40;
const REPLY6: usize = 36;

/// How an echo request ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Echo {
    /// Rejected synchronously (nothing pending).
    Now(Outcome),
    /// Accepted: report it as pending, then complete it with this result after `after_ms`.
    Later { after_ms: u32, result: Outcome },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Addr {
    V4([u8; 4]),
    V6([u8; 16]),
}

/// The address part of a SOCKADDR_INET (28 bytes), by its family.
fn sockaddr(b: &[u8]) -> Option<Addr> {
    match b.u16_at(0)? {
        AF_INET => Some(Addr::V4(b.get(4..8)?.try_into().ok()?)),
        AF_INET6 => Some(Addr::V6(b.get(8..24)?.try_into().ok()?)),
        _ => None,
    }
}

impl Addr {
    fn unspecified(&self) -> bool {
        match self {
            Addr::V4(a) => *a == [0; 4],
            Addr::V6(a) => *a == [0; 16],
        }
    }

    /// An address of this machine in `view`: Windows owns all of 127.0.0.0/8 on its
    /// loopback interface, ::1, and every address an interface of the view has.
    fn local(&self, view: &NetView) -> bool {
        match self {
            Addr::V4(a) => {
                a[0] == 127 || view.ifaces.iter().any(|i| i.v4.iter().any(|(x, _)| x == a))
            }
            Addr::V6(a) => {
                let mut lo = [0u8; 16];
                lo[15] = 1;
                *a == lo || view.ifaces.iter().any(|i| i.v6.iter().any(|(x, _)| x == a))
            }
        }
    }
}

/// The reply structure's size for a destination family and caller bitness (0: none).
fn reply_len(dst: &Addr, bits: u8) -> usize {
    match dst {
        Addr::V4(_) if bits == 32 => REPLY32,
        Addr::V4(_) => REPLY64,
        Addr::V6(_) => REPLY6,
    }
}

/// A reply carrying only a status (Wine's set_reply_ip_status: the structure zeroed).
fn status_reply(dst: &Addr, bits: u8, ip_status: u32) -> Outcome {
    let n = reply_len(dst, bits);
    let mut out = vec![0u8; n];
    let off = if matches!(dst, Addr::V6(_)) { 28 } else { 4 };
    Put(&mut out).u32(off, ip_status);
    Outcome::Done {
        status: STATUS_SUCCESS,
        info: n as u32,
        out,
    }
}

/// A successful echo reply from `from` with `data` (Wine's ipv4_fill_reply /
/// ipv6_fill_reply with no IP options).
fn echo_reply(from: &Addr, bits: u8, user_reply: u64, data: &[u8]) -> Outcome {
    let n = reply_len(from, bits);
    let mut out = vec![0u8; n + data.len()];
    let mut o = Put(&mut out);
    match from {
        Addr::V4(a) => {
            o.bytes(0, a);
            o.u32(4, IP_SUCCESS);
            o.u32(8, 0); // round trip time (ms)
            o.u16(12, data.len() as u16);
            o.u16(14, 1); // num_of_pkts
            let data_ptr = user_reply.wrapping_add(n as u64);
            let opts_ptr = user_reply.wrapping_add(n as u64);
            if bits == 32 {
                o.u32(16, data_ptr as u32);
                o.u8(20, REPLY_TTL);
                o.u32(24, opts_ptr as u32);
            } else {
                o.u64(16, data_ptr);
                o.u8(24, REPLY_TTL);
                o.u64(32, opts_ptr);
            }
        }
        Addr::V6(a) => {
            // IPV6_ADDRESS_EX (packed): port 0, flowinfo 0, address, scope 0.
            o.bytes(6, a);
            o.u32(28, IP_SUCCESS);
            o.u32(32, 0);
        }
    }
    o.bytes(n, data);
    let info = out.len() as u32;
    Outcome::Done {
        status: STATUS_SUCCESS,
        info,
        out,
    }
}

/// An IOCTL_NSIPROXY_WINE_ICMP_ECHO request with an output buffer of `out_len` bytes.
pub fn echo(view: &NetView, input: &[u8], out_len: usize) -> Echo {
    let bad = Echo::Now(Outcome::status(STATUS_INVALID_PARAMETER));
    let (Some(bits), Some(opt_size), Some(req_size)) = (
        input.get(OFF_BITS).copied(),
        input.u32_at(OFF_OPT_SIZE),
        input.u32_at(OFF_REQ_SIZE),
    ) else {
        return bad;
    };
    if input.len() < HDR {
        return bad;
    }
    // ((opt_size + 3) & ~3) + req_size bytes of data must be present (u64: no overflow).
    let data_off = HDR as u64 + ((u64::from(opt_size) + 3) & !3);
    let end = data_off + u64::from(req_size);
    if (input.len() as u64) < end {
        return bad;
    }
    let Some(dst) = input.get(OFF_DST..OFF_DST + 28).and_then(sockaddr) else {
        return bad;
    };
    if out_len < reply_len(&dst, bits) {
        return bad;
    }
    if dst.unspecified() {
        return Echo::Now(Outcome::status(STATUS_INVALID_ADDRESS_WILDCARD));
    }
    // Wine binds the socket to the source address: another family, or an address this
    // machine does not have, fails the bind.
    let src = input.get(OFF_SRC..OFF_SRC + 28).and_then(sockaddr);
    let src_ok = match (src, dst) {
        (Some(s @ Addr::V4(_)), Addr::V4(_)) | (Some(s @ Addr::V6(_)), Addr::V6(_)) => {
            s.unspecified() || s.local(view)
        }
        _ => false,
    };
    if !src_ok {
        return Echo::Now(Outcome::status(STATUS_INVALID_ADDRESS_COMPONENT));
    }
    let timeout = input.u32_at(OFF_TIMEOUT).unwrap_or(0);
    let user_reply = input.u64_at(OFF_USER_REPLY).unwrap_or(0);
    let hop_limit = input.u32_at(OFF_HOP_LIMIT).unwrap_or(0);
    let now = |result| Echo::Later {
        after_ms: 0,
        result,
    };
    if matches!(dst, Addr::V6(_)) && hop_limit == 0 {
        return now(status_reply(&dst, bits, IP_GENERAL_FAILURE));
    }
    if !dst.local(view) {
        return Echo::Later {
            after_ms: timeout,
            result: status_reply(&dst, bits, IP_REQ_TIMED_OUT),
        };
    }
    let data = &input[data_off as usize..end as usize];
    if !data.is_empty() && data.len() > out_len - reply_len(&dst, bits) {
        return now(status_reply(&dst, bits, IP_GENERAL_FAILURE));
    }
    now(echo_reply(&dst, bits, user_reply, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devproto::STATUS_SUCCESS;

    fn req(src: Addr, dst: Addr, bits: u8, data: &[u8], timeout: u32, hop: i32) -> Vec<u8> {
        let mut b = vec![0u8; HDR + data.len()];
        let mut o = Put(&mut b);
        for (off, a) in [(OFF_SRC, src), (OFF_DST, dst)] {
            match a {
                Addr::V4(x) => {
                    o.u16(off, AF_INET);
                    o.bytes(off + 4, &x);
                }
                Addr::V6(x) => {
                    o.u16(off, AF_INET6);
                    o.bytes(off + 8, &x);
                }
            }
        }
        o.u64(OFF_USER_REPLY, 0x1000);
        o.u8(OFF_BITS, bits);
        o.u32(OFF_REQ_SIZE, data.len() as u32);
        o.u32(OFF_TIMEOUT, timeout);
        o.u32(OFF_HOP_LIMIT, hop as u32);
        o.bytes(HDR, data);
        b
    }

    const ANY: Addr = Addr::V4([0; 4]);
    const LO: Addr = Addr::V4([127, 0, 0, 1]);

    fn view() -> NetView {
        NetView::sandbox(0)
    }

    fn later(e: Echo) -> (u32, u32, u32, Vec<u8>) {
        match e {
            Echo::Later {
                after_ms,
                result: Outcome::Done { status, info, out },
            } => (after_ms, status, info, out),
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn loopback_echo_returns_the_data_at_once() {
        let data: Vec<u8> = (0..32).collect();
        for bits in [32u8, 64] {
            let n = if bits == 32 { REPLY32 } else { REPLY64 };
            let (after, st, info, out) =
                later(echo(&view(), &req(ANY, LO, bits, &data, 1000, -1), n + 32));
            assert_eq!((after, st, info as usize), (0, STATUS_SUCCESS, n + 32));
            assert_eq!(&out[0..4], &[127, 0, 0, 1]);
            assert_eq!(out.u32_at(4), Some(IP_SUCCESS));
            assert_eq!(out.u16_at(12), Some(32));
            assert_eq!(out.u16_at(14), Some(1));
            if bits == 32 {
                assert_eq!(out.u32_at(16), Some(0x1000 + REPLY32 as u32));
                assert_eq!(out[20], REPLY_TTL);
            } else {
                assert_eq!(out.u64_at(16), Some(0x1000 + REPLY64 as u64));
                assert_eq!(out[24], REPLY_TTL);
            }
            assert_eq!(&out[n..], &data[..]);
        }
        // Any 127/8 address answers, from itself.
        let (_, _, _, out) = later(echo(
            &view(),
            &req(ANY, Addr::V4([127, 9, 8, 7]), 64, &[], 1, -1),
            REPLY64,
        ));
        assert_eq!(&out[0..4], &[127, 9, 8, 7]);
    }

    #[test]
    fn ipv6_loopback() {
        let mut lo = [0u8; 16];
        lo[15] = 1;
        let (after, st, info, out) = later(echo(
            &view(),
            &req(Addr::V6([0; 16]), Addr::V6(lo), 64, b"abc", 1000, -1),
            REPLY6 + 3,
        ));
        assert_eq!((after, st, info as usize), (0, STATUS_SUCCESS, REPLY6 + 3));
        assert_eq!(&out[6..22], &lo);
        assert_eq!(out.u32_at(28), Some(IP_SUCCESS));
        assert_eq!(&out[REPLY6..], b"abc");
        // hop limit 0 (Ttl 0 in the options) fails like Wine.
        let (_, _, _, out) = later(echo(
            &view(),
            &req(Addr::V6([0; 16]), Addr::V6(lo), 64, b"", 1, 0),
            REPLY6,
        ));
        assert_eq!(out.u32_at(28), Some(IP_GENERAL_FAILURE));
    }

    #[test]
    fn other_hosts_time_out() {
        let (after, st, info, out) = later(echo(
            &view(),
            &req(ANY, Addr::V4([192, 18, 1, 1]), 64, &[0; 32], 30, -1),
            200,
        ));
        assert_eq!((after, st, info as usize), (30, STATUS_SUCCESS, REPLY64));
        assert_eq!(out.u32_at(4), Some(IP_REQ_TIMED_OUT));
        assert_eq!(out.u16_at(12), Some(0));
    }

    #[test]
    fn rejected_requests() {
        let st = |e: Echo| match e {
            Echo::Now(Outcome::Done { status, .. }) => status,
            e => panic!("{e:?}"),
        };
        assert_eq!(
            st(echo(&view(), &req(ANY, ANY, 64, &[], 1, -1), 100)),
            STATUS_INVALID_ADDRESS_WILDCARD
        );
        assert_eq!(
            st(echo(
                &view(),
                &req(Addr::V4([1, 1, 1, 1]), LO, 64, &[], 1, -1),
                100
            )),
            STATUS_INVALID_ADDRESS_COMPONENT
        );
        // Output smaller than the reply structure; truncated input; unknown family.
        assert_eq!(
            st(echo(&view(), &req(ANY, LO, 64, &[], 1, -1), REPLY64 - 1)),
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            st(echo(
                &view(),
                &req(ANY, LO, 64, &[1, 2], 1, -1)[..HDR + 1],
                100
            )),
            STATUS_INVALID_PARAMETER
        );
        let mut r = req(ANY, LO, 64, &[], 1, -1);
        r[OFF_DST] = 7;
        assert_eq!(st(echo(&view(), &r, 100)), STATUS_INVALID_PARAMETER);
        assert_eq!(st(echo(&view(), &[0u8; 10], 100)), STATUS_INVALID_PARAMETER);
        // Huge opt_size/req_size cannot overflow the length check.
        let mut r = req(ANY, LO, 64, &[], 1, -1);
        Put(&mut r).u32(OFF_OPT_SIZE, u32::MAX);
        Put(&mut r).u32(OFF_REQ_SIZE, u32::MAX);
        assert_eq!(st(echo(&view(), &r, 100)), STATUS_INVALID_PARAMETER);
    }

    #[test]
    fn data_larger_than_the_reply_buffer_is_a_general_failure() {
        // iphlpapi.c: ICMP_MINLEN + 1 bytes into sizeof(ICMP_ECHO_REPLY) + ICMP_MINLEN.
        let (after, _, info, out) = later(echo(
            &view(),
            &req(ANY, LO, 64, &[0; 9], 1000, -1),
            REPLY64 + 8,
        ));
        assert_eq!((after, info as usize), (0, REPLY64));
        assert_eq!(out.u32_at(4), Some(IP_GENERAL_FAILURE));
        // No data always fits.
        let (_, _, _, out) = later(echo(&view(), &req(ANY, LO, 64, &[], 1000, -1), REPLY64));
        assert_eq!(out.u32_at(4), Some(IP_SUCCESS));
    }
}
