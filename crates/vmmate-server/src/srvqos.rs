// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The wineserver's main-loop QoS. Wine's server never sets a QoS class on
//! its own thread, so its one request loop runs at whatever it inherits from the process that
//! started it (QOS_CLASS_DEFAULT, or lower from a background spawner) while every client thread
//! that waits on a reply runs at the class arm64ec/0034 maps from its Windows priority. macOS
//! then schedules the loop behind user-interactive work and may park it on an E core, which
//! stretches every server round trip. The native vmmate-server already asks for
//! QOS_CLASS_USER_INTERACTIVE on its request thread (server/mod.rs, `SRV_QOS=0` off); this is
//! the same for the wineserver.
//!
//! fd.c's main_loop calls [`vmm_server_qos`] once, on the main-loop thread, after
//! open_master_socket's fork() (the daemon child) and before the first kevent. It starts no
//! thread (a thread before that fork() breaks the daemon child). Switch `VMMATE_WINESERVER_QOS`:
//! default on, `=0` keeps the inherited class. Either way one
//! stderr line names the class qos_class_self() reads afterwards (wineserver.log for a daemon
//! started from a pipe), the start proof a bench reads.

use crate::host::{pthread_set_qos_class_self_np, qos_class_self};
use crate::shmobj::EnvGet;

/// QOS_CLASS_USER_INTERACTIVE (sys/qos.h).
pub const USER_INTERACTIVE: u32 = 0x21;

/// Does this environment want the main loop at USER_INTERACTIVE? A zero (`0`, `00`, ...: the
/// controller passes any digits) says no; unset, empty or any other value says yes.
pub fn wanted(get: EnvGet) -> bool {
    get("VMMATE_WINESERVER_QOS").is_none_or(|v| v.is_empty() || v.iter().any(|&c| c != b'0'))
}

/// The name of a QoS class (sys/qos.h), or "other".
pub fn class_name(c: u32) -> &'static str {
    match c {
        0x21 => "USER_INTERACTIVE",
        0x19 => "USER_INITIATED",
        0x15 => "DEFAULT",
        0x11 => "UTILITY",
        0x09 => "BACKGROUND",
        0x00 => "UNSPECIFIED",
        _ => "other",
    }
}

/// The start line: `wineserver: vmmate: main loop QoS 0xNN NAME (...)` in `buf`; its length.
pub fn line(buf: &mut [u8; 128], on: bool, ret: i32, class: u32) -> usize {
    let mut n = 0;
    let mut put = |s: &[u8]| {
        let k = s.len().min(buf.len() - n);
        buf[n..n + k].copy_from_slice(&s[..k]);
        n += k;
    };
    const HEX: &[u8; 16] = b"0123456789abcdef";
    put(b"wineserver: vmmate: main loop QoS 0x");
    put(&[HEX[(class >> 4 & 15) as usize], HEX[(class & 15) as usize]]);
    put(b" ");
    put(class_name(class).as_bytes());
    let mut digits = [0u8; 11];
    let mut k = digits.len();
    let mut v = ret.unsigned_abs();
    loop {
        k -= 1;
        digits[k] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if ret < 0 {
        k -= 1;
        digits[k] = b'-';
    }
    match (on, ret, class == USER_INTERACTIVE) {
        (false, ..) => put(b" (VMMATE_WINESERVER_QOS=0: inherited)\n"),
        (true, 0, true) => put(b" (asked USER_INTERACTIVE)\n"),
        (true, 0, false) => put(b" (asked USER_INTERACTIVE, not in effect: no QoS classes here)\n"),
        (true, _, true) => {
            put(b" (in effect; the call returned ");
            put(&digits[k..]);
            put(b")\n");
        }
        (true, ..) => {
            put(b" (USER_INTERACTIVE refused: ");
            put(&digits[k..]);
            put(b")\n");
        }
    }
    n
}

/// Applies the switch to the calling thread; (on, the call's result, the class afterwards).
pub fn apply(get: EnvGet) -> (bool, i32, u32) {
    let on = wanted(get);
    let ret = if on {
        // SAFETY: a plain call that changes only the calling thread's class.
        unsafe { pthread_set_qos_class_self_np(USER_INTERACTIVE, 0) }
    } else {
        0
    };
    // SAFETY: a plain read of the calling thread's class.
    (on, ret, unsafe { qos_class_self() })
}

/// fd.c main_loop, once, on the main-loop thread of the (daemonized) wineserver: the switch, then
/// the start line on stderr.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_server_qos() {
    let (on, ret, class) = apply(&crate::shmobj::env);
    let mut buf = [0u8; 128];
    let n = line(&mut buf, on, ret, class);
    // SAFETY: a write of a stack buffer to stderr.
    unsafe { libc::write(2, buf.as_ptr().cast(), n) };
}

#[cfg(test)]
#[path = "srvqos_tests.rs"]
mod tests;
