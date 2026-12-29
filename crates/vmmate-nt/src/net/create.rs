// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Windows' answers for a socket that cannot be made (engine patch 0125 ("wsasocket-errors"), wineserver
//! `init_socket`).
//!
//! Wine passes an unknown type or a TCP/UDP protocol that does not fit the type on to `socket()` and
//! maps the Unix error. Linux answers `EINVAL` (→ `WSAESOCKTNOSUPPORT`) and `EPROTONOSUPPORT`; Darwin
//! answers `EPROTOTYPE` or `EPROTONOSUPPORT` for an unknown type and `EPROTOTYPE` for a mismatched
//! protocol, so ws2_32:sock `test_WSASocket` got `WSAEPROTOTYPE`/`WSAEPROTONOSUPPORT`/`WSAEAFNOSUPPORT`
//! where Windows says `WSAESOCKTNOSUPPORT` or `WSAEPROTONOSUPPORT`. Under the network namespace an
//! AF_INET socket is an AF_UNIX one that ignores the protocol, so a mismatch was even accepted there.
//! The checks run before any socket is made, after the server's own family and protocol checks.

/// ws2def.h values.
const WS_AF_UNSPEC: i32 = 0;
const WS_AF_INET: i32 = 2;
const WS_AF_INET6: i32 = 23;
const WS_IPPROTO_ICMP: i32 = 1;
const WS_IPPROTO_ICMPV6: i32 = 58;
const WS_SOCK_STREAM: i32 = 1;
const WS_SOCK_DGRAM: i32 = 2;
const WS_IPPROTO_TCP: i32 = 6;
const WS_IPPROTO_UDP: i32 = 17;
pub const WSAESOCKTNOSUPPORT: u32 = 10044;
pub const WSAEPROTONOSUPPORT: u32 = 10043;

/// The Windows error for creating a socket of `family` / `ty` / `protocol` (Windows values), where the
/// server found no Unix type for a non-zero `ty` when `known_type` is false; 0 when Windows would go
/// ahead. For the IP families a stream socket takes only TCP (or 0) and a datagram socket only UDP or
/// ICMP/ICMPv6 (ping sockets, or 0): under the network namespace these become AF_UNIX sockets that would
/// accept any protocol, natively Darwin's `socket()` refuses the rest.
pub fn check(family: i32, ty: i32, protocol: i32, known_type: bool) -> u32 {
    if ty != 0 && !known_type {
        return WSAESOCKTNOSUPPORT;
    }
    if !matches!(family, WS_AF_UNSPEC | WS_AF_INET | WS_AF_INET6) {
        return 0;
    }
    let fits = match ty {
        WS_SOCK_STREAM => matches!(protocol, 0 | WS_IPPROTO_TCP),
        WS_SOCK_DGRAM => match protocol {
            0 | WS_IPPROTO_UDP => true,
            // ping sockets: ICMP for IPv4, ICMPv6 for IPv6
            WS_IPPROTO_ICMP => family != WS_AF_INET6,
            WS_IPPROTO_ICMPV6 => family != WS_AF_INET,
            _ => false,
        },
        _ => true,
    };
    if fits { 0 } else { WSAEPROTONOSUPPORT }
}

/// `init_socket` before `socket()`: the Windows error (a `WSAE*` value) or 0.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sock_create_check(
    family: i32,
    ty: i32,
    protocol: i32,
    known_type: i32,
) -> u32 {
    check(family, ty, protocol, known_type != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_answers() {
        // ws2_32:sock test_WSASocket rows 2, 3, 12, 17, 18, 21
        assert_eq!(
            check(WS_AF_INET, 0xdead, WS_IPPROTO_TCP, false),
            WSAESOCKTNOSUPPORT
        );
        assert_eq!(
            check(WS_AF_INET, -1, WS_IPPROTO_TCP, false),
            WSAESOCKTNOSUPPORT
        );
        assert_eq!(check(WS_AF_INET, 0xdead, 0, false), WSAESOCKTNOSUPPORT);
        assert_eq!(
            check(WS_AF_INET, WS_SOCK_STREAM, WS_IPPROTO_UDP, true),
            WSAEPROTONOSUPPORT
        );
        assert_eq!(
            check(WS_AF_INET, WS_SOCK_DGRAM, WS_IPPROTO_TCP, true),
            WSAEPROTONOSUPPORT
        );
        assert_eq!(
            check(WS_AF_UNSPEC, 0xdead, WS_IPPROTO_UDP, false),
            WSAESOCKTNOSUPPORT
        );
        // other protocols a namespace socket would have accepted
        assert_eq!(
            check(WS_AF_INET, WS_SOCK_STREAM, WS_IPPROTO_ICMP, true),
            WSAEPROTONOSUPPORT
        );
        assert_eq!(
            check(WS_AF_INET6, WS_SOCK_DGRAM, 2, true),
            WSAEPROTONOSUPPORT
        ); // IGMP
        // what goes ahead
        assert_eq!(check(WS_AF_INET, WS_SOCK_STREAM, 0, true), 0);
        assert_eq!(check(WS_AF_INET, WS_SOCK_STREAM, WS_IPPROTO_TCP, true), 0);
        assert_eq!(check(WS_AF_INET6, WS_SOCK_DGRAM, WS_IPPROTO_UDP, true), 0);
        assert_eq!(check(WS_AF_INET, WS_SOCK_DGRAM, WS_IPPROTO_ICMP, true), 0); // ping sockets
        assert_eq!(
            check(WS_AF_INET6, WS_SOCK_DGRAM, WS_IPPROTO_ICMPV6, true),
            0
        );
        assert_eq!(check(WS_AF_INET, 0, WS_IPPROTO_TCP, false), 0); // type 0: ws2_32 fills it
        assert_eq!(check(WS_AF_INET, 3, 255, true), 0); // raw takes any protocol
        assert_eq!(check(6, WS_SOCK_DGRAM, 1000, true), 0); // IPX keeps its own protocols
    }
}

/// The errno to report for a failed `bind()` (engine patch 0125 ("wsasocket-errors")): Darwin refuses an IPv6
/// address whose scope id names no interface with `EINVAL`, where Windows says `WSAEADDRNOTAVAIL`
/// (ws2_32:sock test_bind, once per link-local address of the host). Other errors stay.
pub fn bind_errno(family: i32, scope_id: u32, err: i32) -> i32 {
    if family == libc::AF_INET6
        && err == libc::EINVAL
        && scope_id != 0
        && !interface_exists(scope_id)
    {
        libc::EADDRNOTAVAIL
    } else {
        err
    }
}

fn interface_exists(index: u32) -> bool {
    let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: `name` is a live IF_NAMESIZE buffer, the size if_indextoname requires.
    !unsafe { libc::if_indextoname(index, name.as_mut_ptr()) }.is_null()
}

/// `bind()` failed with `err` on an address of Unix `family` and IPv6 `scope_id`: the errno to map.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sock_bind_errno(family: i32, scope_id: u32, err: i32) -> i32 {
    bind_errno(family, scope_id, err)
}

#[cfg(test)]
mod bind_tests {
    use super::*;

    #[test]
    fn scope_ids() {
        assert_eq!(
            bind_errno(libc::AF_INET6, 0xabacab, libc::EINVAL),
            libc::EADDRNOTAVAIL
        );
        assert_eq!(bind_errno(libc::AF_INET6, 1, libc::EINVAL), libc::EINVAL); // lo0 exists
        assert_eq!(bind_errno(libc::AF_INET6, 0, libc::EINVAL), libc::EINVAL);
        assert_eq!(
            bind_errno(libc::AF_INET, 0xabacab, libc::EINVAL),
            libc::EINVAL
        );
        assert_eq!(
            bind_errno(libc::AF_INET6, 0xabacab, libc::EADDRINUSE),
            libc::EADDRINUSE
        );
    }
}
