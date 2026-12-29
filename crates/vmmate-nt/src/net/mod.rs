// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Winsock on macOS sockets (docs/designs/k3-sync.md §16, engine patch 0113 ("winsock")).
//!
//! Wine's AFD layer (ntdll's `unix/socket.c`, the wineserver's `sock.c`) was written against
//! Linux socket semantics. macOS differs in ways a Windows program sees:
//!
//! - [`sockopt`]: option values. A Darwin boolean option reads back as its flag bit
//!   (`SO_BROADCAST` gives 0x20, `TCP_NODELAY` 4) where Windows gives 1; IPv4 options refuse a
//!   1- or 2-byte value that Windows (and Linux) take as a byte; IPv6 options refuse a value
//!   longer than an int; `IP_UNICAST_IF`/`IPV6_UNICAST_IF` are `IP_BOUND_IF`/`IPV6_BOUND_IF`.
//! - [`cmsg`]: `IP_RECVTTL`/`IP_RECVTOS` deliver their control messages under the option's own
//!   type with a byte of data, not as `IP_TTL`/`IP_TOS` with an int.
//! - [`oob`]: `poll()` never reports urgent (out-of-band) TCP data; the wineserver asks
//!   [`oob::vmm_sock_pollpri`] where it asked `poll()` for `POLLPRI` (its kqueue loop
//!   watches `EVFILT_EXCEPT`/`NOTE_OOB`).
//! - [`route`]: interface address changes (`SIO_ADDRESS_LIST_CHANGE`) come from a `PF_ROUTE`
//!   socket instead of Linux's netlink.
//!
//! Switch: `VMMATE_NT_OFF=sock_opts` (and with it `VMMATE_NT_NET=0`, `VMMATE_NT=0`) sends
//! option values and control messages back to Wine's code. The wineserver pieces ([`oob`],
//! [`route`]) fill gaps where Wine had no macOS code at all and are always on.

pub mod afd;
pub mod cmsg;
pub mod create;
pub mod oob;
pub mod route;
pub mod sockopt;

use core::sync::atomic::{AtomicU32, Ordering};

const OFF: u32 = 1;
const ON: u32 = 2;
static STATE: AtomicU32 = AtomicU32::new(0);

/// `sock_opts` routes to Rust (read once per process).
pub fn enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        ON => true,
        OFF => false,
        _ => {
            let on = crate::config().routes_to_rust(b"sock_opts", crate::family::Family::Net);
            STATE.store(if on { ON } else { OFF }, Ordering::Relaxed);
            on
        }
    }
}

/// 1 when `sock_opts` routes to Rust: ntdll's `IP_UNICAST_IF` mapping onto `IP_BOUND_IF` needs the
/// byte-order conversion here, so with the switch off it answers as Wine did (not supported).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sock_opts_on() -> i32 {
    enabled() as i32
}

#[cfg(test)]
pub(crate) fn force(on: bool) {
    STATE.store(if on { ON } else { OFF }, Ordering::Relaxed);
}
