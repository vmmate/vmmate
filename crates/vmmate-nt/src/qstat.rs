// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! M0 attribution counters for the message queue (docs/designs/inproc-msgqueue-afd.md §1a, §6).
//!
//! SRB2's title screen spends ~1.3 ms in each of ~36 `get_message` round trips per second while the
//! wineserver is idle. Four hypotheses (H1 kept requests make every peek a request, H2 a QS bit
//! that never clears, H3 the server wakes late, H4 driver messages) are told apart by:
//!
//! - why win32u's `check_queue_bits` (patch 0015's peek pre-check) fell through to the server
//!   ([`vmm_nt_qbits`]): pending kept requests by kind (H1), each signalled or to-be-cleared QS bit
//!   (H2), `internal` with QS_HARDWARE (H4), hung-queue refresh, a mask change;
//! - each `get_message` round trip split into the client's wall time, the time from the client's
//!   send to the handler's start (the server's wake delay, H3), the handler's own time and the way
//!   back ([`vmm_nt_getmsg_time`]); the request carries the client's send time and the reply the
//!   handler's start and duration (CLOCK_UPTIME_RAW nanoseconds on both sides, one clock).
//!
//! The counters go to the `.vmmate-ntstats` pseudo columns (`q.*`, `gm.*`, stats.rs), so the
//! per-second rates appear in perf-cliff's `nt_delta` with no script change, and to one line on
//! stderr at exit with `VMMATE_NT_QSTATS=1`. Plain counters, no effect on behaviour.

use crate::stats::{self, pseudo};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// `check_queue_bits`'s outcome ([`vmm_nt_qbits`] `reason`).
pub mod why {
    /// Served in the process (no request).
    pub const LOCAL: u32 = 0;
    /// Kept requests were pending (`bits`: [`super::kept`] mask).
    pub const PENDING: u32 = 1;
    /// `internal` and the queue's internal bits hold QS_HARDWARE.
    pub const INTERNAL: u32 = 2;
    /// The wake or changed mask needed an update (not a peek).
    pub const MASK: u32 = 3;
    /// A wake bit matched the signal bits (`bits`: those bits).
    pub const SIGNAL: u32 = 4;
    /// A changed bit needed clearing (`bits`: those bits).
    pub const CLEAR: u32 = 5;
    /// The queue was not accessed for 3 s (hung-queue refresh).
    pub const HUNG: u32 = 6;
    /// The shared queue could not be read.
    pub const STATUS: u32 = 7;
}

/// Kinds of kept (patch 0050) requests, as bits of [`why::PENDING`]'s `bits`.
pub mod kept {
    pub const REDRAW: u32 = 1;
    pub const SET_TIMER: u32 = 2;
    pub const KILL_TIMER: u32 = 4;
    pub const INIT_WINDOW: u32 = 8;
    pub const WINDOW_TEXT: u32 = 16;
    pub const OTHER: u32 = 32;
}

const QS_BITS: u32 = 13;

/// Process-wide totals for the exit line: q.* then gm.* in pseudo order.
static TOTALS: [AtomicU64; pseudo::N] = [const { AtomicU64::new(0) }; pseudo::N];
static PRINT: AtomicU32 = AtomicU32::new(0);

pub(crate) fn add(k: u32, n: u64) {
    if let Some(t) = TOTALS.get(k as usize) {
        t.fetch_add(n, Ordering::Relaxed);
    }
    stats::pseudo_add(k, n.min(u32::MAX as u64) as u32);
}

/// The process-wide total of pseudo column `k` counted here (tests, the exit line).
pub fn total(k: u32) -> u64 {
    TOTALS
        .get(k as usize)
        .map_or(0, |t| t.load(Ordering::Relaxed))
}

fn arm_print() {
    if PRINT.load(Ordering::Relaxed) != 0 {
        return;
    }
    if PRINT.swap(1, Ordering::Relaxed) == 0 && env_is(b"VMMATE_NT_QSTATS\0", b"1") {
        // SAFETY: registering a plain extern "C" function.
        unsafe { libc::atexit(print) };
    }
}

pub(crate) fn env_is(name: &[u8], val: &[u8]) -> bool {
    #[cfg(test)]
    {
        let _ = (name, val);
        false
    }
    #[cfg(not(test))]
    // SAFETY: NUL-terminated name; read-only lookup.
    unsafe {
        let p = libc::getenv(name.as_ptr().cast());
        !p.is_null() && core::ffi::CStr::from_ptr(p).to_bytes() == val
    }
}

extern "C" fn print() {
    print_range(b"qstat", pseudo::Q_LOCAL, pseudo::N as u32);
}

/// One `vmmate-nt: <tag> pid N: name value ...` line for pseudo columns `from..to` (non-zero only).
pub(crate) fn print_range(tag: &[u8], from: u32, to: u32) {
    use core::fmt::Write;
    let mut b = crate::log::Buf::<1024>::new();
    // SAFETY: plain libc call.
    let _ = write!(b, "{} pid {}:", crate::log::Bytes(tag), unsafe {
        libc::getpid()
    });
    for k in from..to {
        let v = total(k);
        if v != 0 {
            let _ = write!(b, " {} {v}", pseudo::NAMES[k as usize]);
        }
    }
    crate::log::line(format_args!("{}", crate::log::Bytes(b.as_bytes())));
}

/// Records one `check_queue_bits` outcome (`reason`: a [`why`] constant; `bits` as documented
/// there).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_qbits(reason: u32, bits: u32) {
    arm_print();
    match reason {
        why::LOCAL => add(pseudo::Q_LOCAL, 1),
        why::PENDING => {
            add(pseudo::Q_PENDING, 1);
            for k in 0..6 {
                if bits & (1 << k) != 0 {
                    add(pseudo::Q_PENDING_KIND + k, 1);
                }
            }
        }
        why::INTERNAL => add(pseudo::Q_INTERNAL, 1),
        why::MASK => add(pseudo::Q_MASK, 1),
        why::SIGNAL | why::CLEAR => {
            let base = if reason == why::SIGNAL {
                pseudo::Q_SIGNAL_BIT
            } else {
                pseudo::Q_CLEAR_BIT
            };
            for k in 0..QS_BITS {
                if bits & (1 << k) != 0 {
                    add(base + k, 1);
                }
            }
        }
        why::HUNG => add(pseudo::Q_HUNG, 1),
        _ => add(pseudo::Q_STATUS, 1),
    }
}

/// The histogram bucket of a duration in nanoseconds (< 10 us, < 100 us, < 1 ms, < 10 ms, more).
pub const fn bucket(ns: u64) -> u32 {
    if ns < 10_000 {
        0
    } else if ns < 100_000 {
        1
    } else if ns < 1_000_000 {
        2
    } else if ns < 10_000_000 {
        3
    } else {
        4
    }
}

/// The parts of one get_message round trip, all in nanoseconds: (total, wake, handler, back);
/// wake/handler/back are None when the server sent no timestamps (an old server, or clocks that
/// disagree, which one clock never does: then the split is dropped, not guessed).
pub fn split(sent: u64, srv_start: u64, srv_ns: u64, done: u64) -> (u64, Option<(u64, u64, u64)>) {
    let total = done.saturating_sub(sent);
    if srv_start == 0 || srv_start < sent || srv_start.saturating_add(srv_ns) > done {
        return (total, None);
    }
    let wake = srv_start - sent;
    let back = done - (srv_start + srv_ns);
    (total, Some((wake, srv_ns, back)))
}

static GM_TIMING: AtomicU32 = AtomicU32::new(0);

/// Whether ntdll times get_message round trips (M0 (c)): opt-in, `VMMATE_NT_ON=gmtime` (the perf-cliff
/// bench runs), off by default so a normal get_message carries no timestamps and the server takes no clock.
/// Read once per process.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_getmsg_timing() -> i32 {
    let m = GM_TIMING.load(Ordering::Relaxed);
    if m != 0 {
        return (m - 1) as i32;
    }
    let on = crate::config().opted_in(b"gmtime", crate::family::Family::Queue) as u32;
    GM_TIMING.store(on + 1, Ordering::Relaxed);
    on as i32
}

/// Records one get_message round trip (CLOCK_UPTIME_RAW nanoseconds): `sent` before the request
/// was written, `srv_start`/`srv_ns` from the reply (0: none), `done` after the reply was read;
/// `batched`: the request travelled in an vmm_batch behind kept requests (patch 0050).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_getmsg_time(
    sent: u64,
    srv_start: u64,
    srv_ns: u64,
    done: u64,
    batched: i32,
) {
    arm_print();
    let (total, parts) = split(sent, srv_start, srv_ns, done);
    add(pseudo::GM_CALLS, 1);
    if batched != 0 {
        add(pseudo::GM_BATCHED, 1);
    }
    add(pseudo::GM_TOTAL_US, total / 1000);
    add(pseudo::GM_TOTAL_HIST + bucket(total), 1);
    if let Some((wake, srv, back)) = parts {
        add(pseudo::GM_WAKE_US, wake / 1000);
        add(pseudo::GM_SRV_US, srv / 1000);
        add(pseudo::GM_BACK_US, back / 1000);
        add(pseudo::GM_WAKE_HIST + bucket(wake), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets() {
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(9_999), 0);
        assert_eq!(bucket(10_000), 1);
        assert_eq!(bucket(999_999), 2);
        assert_eq!(bucket(1_300_000), 3);
        assert_eq!(bucket(u64::MAX), 4);
    }

    #[test]
    fn split_parts_add_up_and_bad_stamps_are_dropped() {
        let (t, p) = split(1_000, 1_500, 200, 2_000);
        assert_eq!(t, 1_000);
        let (w, s, b) = p.unwrap();
        assert_eq!((w, s, b), (500, 200, 300));
        assert_eq!(w + s + b, t);
        assert_eq!(split(1_000, 0, 0, 2_000).1, None);
        assert_eq!(split(1_000, 900, 10, 2_000).1, None);
        assert_eq!(split(1_000, 1_500, 600, 2_000).1, None);
        assert_eq!(split(2_000, 0, 0, 1_000).0, 0);
    }

    #[test]
    fn reasons_count_by_bit() {
        let before = total(pseudo::Q_SIGNAL_BIT + 5);
        let pend = total(pseudo::Q_PENDING_KIND);
        vmm_nt_qbits(why::SIGNAL, 0x20 | 0x10);
        vmm_nt_qbits(why::PENDING, kept::REDRAW | kept::OTHER);
        assert_eq!(total(pseudo::Q_SIGNAL_BIT + 5), before + 1);
        assert!(total(pseudo::Q_SIGNAL_BIT + 4) >= 1);
        assert_eq!(total(pseudo::Q_PENDING_KIND), pend + 1);
        assert!(total(pseudo::Q_PENDING_KIND + 5) >= 1);
        let gm = total(pseudo::GM_CALLS);
        vmm_nt_getmsg_time(1_000, 1_300_000, 10_000, 1_400_000, 1);
        assert_eq!(total(pseudo::GM_CALLS), gm + 1);
        assert!(total(pseudo::GM_WAKE_HIST + 3) >= 1);
    }
}
