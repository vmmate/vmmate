// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Received control messages Darwin labels differently from Linux (ntdll's
//! `convert_control_headers`, engine patch 0113 ("winsock")).
//!
//! With `IP_RECVTTL` on, Linux delivers an `IP_TTL` message holding an int; Darwin delivers an
//! `IP_RECVTTL` message holding one byte. `IP_RECVTOS` is the same with `IP_TOS` (Linux sends
//! a byte there too). Windows' `WSARecvMsg` gives `IP_TTL` / `IP_TOS` with an int, which is what
//! ws2_32:sock `test_ip_pktinfo`-style callers check (type, length and a TTL of at least 32).

use super::sockopt::{IP_RECVTOS, IP_RECVTTL, IPPROTO_IP};

/// Windows' `IP_TOS` and `IP_TTL` (ws2ipdef.h).
pub const WS_IP_TOS: u32 = 3;
pub const WS_IP_TTL: u32 = 4;

/// The Windows type and int value for a Darwin IPv4 control message Wine does not know, or
/// None.
pub fn ip_int_message(level: i32, ty: i32, data: &[u8]) -> Option<(u32, u32)> {
    if level != IPPROTO_IP || data.is_empty() {
        return None;
    }
    let ws = match ty {
        IP_RECVTTL => WS_IP_TTL,
        IP_RECVTOS => WS_IP_TOS,
        _ => return None,
    };
    let v = if data.len() >= 4 {
        u32::from_le_bytes([data[0], data[1], data[2], data[3]])
    } else {
        data[0] as u32
    };
    Some((ws, v))
}

/// For a control message of `level`/`ty` with `len` bytes of data: 1 with Windows' type and the
/// int value set, 0 when it is not one of these (or `sock_opts` is off).
///
/// # Safety
/// `data` is readable for `len` bytes; `ws_type` and `value` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sock_cmsg_int(
    level: i32,
    ty: i32,
    data: *const u8,
    len: u32,
    ws_type: *mut u32,
    value: *mut u32,
) -> i32 {
    if data.is_null() || ws_type.is_null() || value.is_null() || !super::enabled() {
        return 0;
    }
    // SAFETY: `data` is non-null (checked above) and readable for `len` bytes per this fn's
    // contract.
    let d = unsafe { core::slice::from_raw_parts(data, len as usize) };
    match ip_int_message(level, ty, d) {
        Some((t, v)) => {
            // SAFETY: `ws_type` and `value` are non-null (checked above) and writable per this fn's
            // contract.
            unsafe {
                *ws_type = t;
                *value = v;
            }
            1
        }
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages() {
        assert_eq!(
            ip_int_message(IPPROTO_IP, IP_RECVTTL, &[64]),
            Some((WS_IP_TTL, 64))
        );
        assert_eq!(
            ip_int_message(IPPROTO_IP, IP_RECVTOS, &[0]),
            Some((WS_IP_TOS, 0))
        );
        assert_eq!(
            ip_int_message(IPPROTO_IP, IP_RECVTTL, &[64, 0, 0, 0]),
            Some((WS_IP_TTL, 64))
        );
        assert_eq!(ip_int_message(IPPROTO_IP, 26, &[0; 12]), None);
        assert_eq!(ip_int_message(41, IP_RECVTTL, &[1]), None);
        assert_eq!(ip_int_message(IPPROTO_IP, IP_RECVTTL, &[]), None);
    }

    /// The host really labels them so: a datagram to ourselves with both options on.
    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "Darwin's option and cmsg numbers against the host: Mac only"
    )]
    fn host_labels() {
        // SAFETY: test-local socket calls: every pointer is to a live local of the size passed.
        unsafe {
            let s = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            assert!(s >= 0);
            let mut a: libc::sockaddr_in = core::mem::zeroed();
            a.sin_family = libc::AF_INET as _;
            a.sin_addr.s_addr = u32::to_be(0x7f00_0001);
            let mut al = core::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            assert_eq!(
                libc::bind(s, (&a as *const libc::sockaddr_in).cast(), al),
                0
            );
            assert_eq!(
                libc::getsockname(s, (&mut a as *mut libc::sockaddr_in).cast(), &mut al),
                0
            );
            let on: i32 = 1;
            libc::setsockopt(s, IPPROTO_IP, IP_RECVTTL, (&on as *const i32).cast(), 4);
            libc::setsockopt(s, IPPROTO_IP, IP_RECVTOS, (&on as *const i32).cast(), 4);
            assert_eq!(
                libc::sendto(
                    s,
                    b"x".as_ptr().cast(),
                    1,
                    0,
                    (&a as *const libc::sockaddr_in).cast(),
                    al
                ),
                1
            );
            let mut buf = [0u8; 4];
            let mut ctl = [0u64; 16];
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: 4,
            };
            let mut m: libc::msghdr = core::mem::zeroed();
            m.msg_iov = &mut iov;
            m.msg_iovlen = 1;
            m.msg_control = ctl.as_mut_ptr().cast();
            m.msg_controllen = core::mem::size_of_val(&ctl) as _;
            assert_eq!(libc::recvmsg(s, &mut m, 0), 1);
            let mut seen = 0;
            let mut c = libc::CMSG_FIRSTHDR(&m);
            while !c.is_null() {
                let d = libc::CMSG_DATA(c);
                let n = (*c).cmsg_len as usize - (d as usize - c as usize);
                let data = core::slice::from_raw_parts(d, n);
                if let Some((t, v)) = ip_int_message((*c).cmsg_level, (*c).cmsg_type, data) {
                    if t == WS_IP_TTL {
                        assert!(v >= 32);
                    }
                    seen += 1;
                }
                c = libc::CMSG_NXTHDR(&m, c);
            }
            assert_eq!(seen, 2);
            libc::close(s);
        }
    }
}
