// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! The process's timer resolution, as Windows keeps it (patch 0047).
//!
//! Windows ends a timed wait on a tick of the system timer, which runs every 15.625 ms
//! unless a process asks for a finer one (`timeBeginPeriod` -> `NtSetTimerResolution`;
//! since Windows 10 2004 the request only applies to the process that made it). A
//! `select()` / `Socket.Poll()` loop with a 1 ms timeout therefore wakes 64 times a second
//! on Windows. Wine ends every timeout at the exact deadline, so the same loop wakes ~1,000
//! times a second, and on Wine each poll is a wineserver round trip plus a server timer:
//! SMA Sunny Explorer's poll loop alone was 30-40 % of a core with its window idle.
//!
//! This module keeps the resolution the process asked for (Windows' rules: one request per
//! process, 0.5 ms finest, 15.625 ms default) and rounds a relative timeout up to the next
//! tick of that resolution on the monotonic clock, as Windows' tick-driven timer expiry
//! does. Rounding is applied only where the caller asks for it (patch 0047: AFD poll
//! timeouts) and never when the process asked for 1 ms or finer: such a process keeps
//! exact deadlines (finer than Windows, which is harmless). Zero, absolute and infinite
//! timeouts are never changed.
//!
//! No allocation, no std; state is two atomics.

use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};

/// Windows' default (and coarsest) timer period, in 100 ns units.
pub const DEFAULT_RES: u32 = 156_250;
/// The finest period Windows grants (0.5 ms).
pub const FINEST_RES: u32 = 5_000;
/// At or below this resolution (1 ms) timeouts are left exact.
pub const PRECISE_RES: u32 = 10_000;
/// `STATUS_TIMER_RESOLUTION_NOT_SET`.
pub const STATUS_TIMER_RESOLUTION_NOT_SET: u32 = 0xC000_0245;
/// Timeouts longer than this (in 100 ns, ~1 day) are left alone: rounding them is moot.
const MAX_ROUNDED: i64 = 864_000_000_000;

/// The process's outstanding request (0 = none), in 100 ns.
static REQUEST: AtomicU32 = AtomicU32::new(0);
/// 1 = round timeouts (default), 0 = Wine's exact deadlines (`VMMATE_TIMER_COALESCE=0`).
static ENABLED: AtomicI32 = AtomicI32::new(1);

/// The resolution in effect for this process.
pub fn current() -> u32 {
    match REQUEST.load(Ordering::Relaxed) {
        0 => DEFAULT_RES,
        r => r,
    }
}

/// `NtSetTimerResolution`: `set` records (or replaces) this process's request, clamped to
/// what Windows grants; otherwise drops it (`STATUS_TIMER_RESOLUTION_NOT_SET` when there
/// was none). Returns the NTSTATUS and the resolution now in effect.
pub fn set(desired: u32, set: bool) -> (u32, u32) {
    if set {
        let r = desired.clamp(FINEST_RES, DEFAULT_RES);
        REQUEST.store(r, Ordering::Relaxed);
        (0, current())
    } else if REQUEST.swap(0, Ordering::Relaxed) == 0 {
        (STATUS_TIMER_RESOLUTION_NOT_SET, current())
    } else {
        (0, current())
    }
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on as i32, Ordering::Relaxed);
}

/// Rounds an NT timeout (100 ns; negative = relative) so that it ends on the next tick of
/// `res` at or after its deadline, `now` being the monotonic clock in 100 ns. Returns the
/// timeout unchanged when it is not a short relative one or `res` is precise.
pub fn round_with(res: u32, now: u64, timeout: i64) -> i64 {
    if res <= PRECISE_RES || timeout >= 0 || timeout == i64::MIN || -timeout > MAX_ROUNDED {
        return timeout;
    }
    let rel = (-timeout) as u64;
    let res = res as u64;
    let Some(deadline) = now.checked_add(rel) else {
        return timeout;
    };
    let aligned = deadline.div_ceil(res).saturating_mul(res);
    let new_rel = aligned.saturating_sub(now).max(rel);
    -(new_rel.min(i64::MAX as u64) as i64)
}

/// [`round_with`] at this process's resolution (unchanged when disabled).
pub fn round(now: u64, timeout: i64) -> i64 {
    if ENABLED.load(Ordering::Relaxed) == 0 {
        return timeout;
    }
    round_with(current(), now, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;

    #[test]
    fn short_relative_timeouts_end_on_the_next_default_tick() {
        let r = DEFAULT_RES as u64;
        // A loop that just woke on a tick: 1 ms later becomes the next tick (64 polls/s).
        let now = 1000 * r + 20;
        assert_eq!(
            round_with(DEFAULT_RES, now, -MS),
            -((1001 * r - now) as i64)
        );
        // Mid-period: ends on the tick after the deadline, never before the deadline.
        for off in [0u64, 1, 5_000, 100_000, 156_249] {
            let now = 77 * r + off;
            for t in [1i64, 9_999, 10_000, 156_250, 200_000, 1_000_000] {
                let got = -round_with(DEFAULT_RES, now, -t);
                assert!(got >= t, "woke early: {got} < {t}");
                assert_eq!((now + got as u64) % r, 0, "not on a tick");
                assert!(got < t + r as i64, "more than one period late");
            }
        }
    }

    #[test]
    fn zero_absolute_infinite_and_long_timeouts_are_unchanged() {
        for t in [0i64, 1, 5 * MS, i64::MIN, -(MAX_ROUNDED + 1), i64::MAX] {
            assert_eq!(round_with(DEFAULT_RES, 123_456_789, t), t);
        }
    }

    #[test]
    fn precise_resolutions_keep_exact_deadlines() {
        for res in [FINEST_RES, PRECISE_RES] {
            assert_eq!(round_with(res, 123_456, -MS), -MS);
            assert_eq!(round_with(res, 123_456, -3), -3);
        }
        // A coarser request (e.g. timeBeginPeriod(5)) rounds to 5 ms ticks.
        let got = -round_with(50_000, 10, -MS);
        assert_eq!(got, 50_000 - 10);
    }

    #[test]
    fn requests_follow_windows_rules() {
        // One test owns the process-wide state (tests run in threads).
        assert_eq!(set(0, false).0, STATUS_TIMER_RESOLUTION_NOT_SET);
        assert_eq!(current(), DEFAULT_RES);
        assert_eq!(set(10_000, true), (0, 10_000));
        assert_eq!(set(1, true), (0, FINEST_RES), "clamped to 0.5 ms");
        assert_eq!(
            set(10_000_000, true),
            (0, DEFAULT_RES),
            "clamped to the default"
        );
        assert_eq!(
            set(20_000, true),
            (0, 20_000),
            "a new request replaces the old one"
        );
        assert_eq!(set(0, false), (0, DEFAULT_RES));
        assert_eq!(set(0, false).0, STATUS_TIMER_RESOLUTION_NOT_SET);
        // While a 1 ms request is out, timeouts are exact; disabled, they always are.
        set(10_000, true);
        assert_eq!(round(1, -MS), -MS);
        set(0, false);
        assert_ne!(round(1, -MS), -MS);
        set_enabled(false);
        assert_eq!(round(1, -MS), -MS);
        set_enabled(true);
    }
}
