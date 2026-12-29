// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Interface address changes for `SIO_ADDRESS_LIST_CHANGE` (engine patch 0113 ("winsock"), wineserver
//! `sock.c`).
//!
//! Wine's server waits for address changes on a Linux netlink socket and had nothing on macOS:
//! the ioctl failed with `WSAEOPNOTSUPP`, so programs that wait for the network to change (and
//! ws2_32:sock `test_address_list_change`) failed at once. On macOS the server reads a
//! `PF_ROUTE` socket (IPv4 messages only, as Wine's netlink group is IPv4 addresses) and asks
//! [`vmm_route_addr_change`] whether what it read announces a new or removed address.

/// <net/route.h>
pub const RTM_VERSION: u8 = 5;
pub const RTM_NEWADDR: u8 = 12;
pub const RTM_DELADDR: u8 = 13;

/// The routing messages in `buf` (each starts with u16 length, u8 version, u8 type) include an
/// address added or removed. A message the read cut short still counts by its header; after it,
/// or a malformed length, the walk ends.
pub fn addr_change(buf: &[u8]) -> bool {
    let mut off = 0usize;
    while off + 4 <= buf.len() {
        let len = u16::from_ne_bytes([buf[off], buf[off + 1]]) as usize;
        let (ver, ty) = (buf[off + 2], buf[off + 3]);
        // the type counts even when the read cut the message short (the server's buffer is
        // PIPE_BUF; address messages are about 100 bytes)
        if ver == RTM_VERSION && (ty == RTM_NEWADDR || ty == RTM_DELADDR) {
            return true;
        }
        if len < 4 || off + len > buf.len() {
            break;
        }
        off += len;
    }
    false
}

/// 1 when the routing messages read into `buf` (`len` bytes) announce an address change.
///
/// # Safety
/// `buf` is readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_route_addr_change(buf: *const u8, len: u32) -> i32 {
    if buf.is_null() {
        return 0;
    }
    // SAFETY: `buf` is non-null (checked above) and readable for `len` bytes per this fn's
    // contract.
    addr_change(unsafe { core::slice::from_raw_parts(buf, len as usize) }) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(ty: u8, len: u16) -> std::vec::Vec<u8> {
        let mut v = std::vec![0u8; len as usize];
        v[..2].copy_from_slice(&len.to_ne_bytes());
        v[2] = RTM_VERSION;
        v[3] = ty;
        v
    }

    #[test]
    fn walks_messages() {
        let mut b = msg(1, 92); // RTM_ADD
        b.extend(msg(14, 112)); // RTM_IFINFO
        assert!(!addr_change(&b));
        b.extend(msg(RTM_NEWADDR, 20));
        assert!(addr_change(&b));
        assert!(addr_change(&msg(RTM_DELADDR, 20)));
        // truncated: the header still names the type
        let t = msg(RTM_NEWADDR, 20);
        assert!(addr_change(&t[..10]));
        // a truncated message of another type ends the walk
        let mut u = msg(1, 200);
        u.extend(msg(RTM_NEWADDR, 20));
        assert!(!addr_change(&u[..150]));
        // a zero length cannot loop
        let mut z = msg(1, 20);
        z[0] = 0;
        z[1] = 0;
        assert!(!addr_change(&z));
        // wrong version
        let mut w = msg(RTM_NEWADDR, 20);
        w[2] = 4;
        assert!(!addr_change(&w));
    }

    #[test]
    fn host_route_socket_opens() {
        // SAFETY: socket() takes no pointers.
        let s = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_INET) };
        assert!(s >= 0);
        // SAFETY: closes the socket this test opened.
        unsafe { libc::close(s) };
    }
}
