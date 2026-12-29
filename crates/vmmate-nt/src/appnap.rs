// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! App Nap policy for winemac.drv (MISMATCH-OS M1, engine patch arm64ec/0074): which NSActivity the process
//! holds. winemac reports its state and keeps only the begin/end activity calls
//! (`vmm_appnap_options`, resolved from ntdll.so with dlsym as patch 0204 does).
//!
//! Wine opts out of App Nap with `NSActivityUserInitiatedAllowingIdleSystemSleep` when the process
//! turns Regular. vmmate's agent runs (`VMMATE_AGENT=1`, every controller command) stay Accessory
//! and never took it, so a covered or minimised game was eligible for timer coalescing, a lower
//! priority and I/O throttling; agent processes therefore hold the
//! same activity. While a window covers a screen (a fullscreen game) the process also holds
//! `NSActivityLatencyCritical`, which turns off timer coalescing as a game expects of its
//! `timeBeginPeriod(1)` waits; a hidden app (Cmd-H) gives it up (it cost power
//! only). `EnableAppNap` in the registry wins over everything.

/// The process runs in agent mode (Accessory, `VMMATE_AGENT=1`).
pub const ST_AGENT: u32 = 1;
/// A Wine window covers a screen on the active Space.
pub const ST_FULLSCREEN: u32 = 2;
/// The app is hidden (`[NSApp isHidden]`).
pub const ST_HIDDEN: u32 = 4;
/// winemac's `EnableAppNap` is set.
pub const ST_APP_NAP: u32 = 8;

/// `NSActivityUserInitiatedAllowingIdleSystemSleep` (Foundation's NSProcessInfo.h).
pub const USER_INITIATED_ALLOWING_IDLE_SLEEP: u64 = 0x00FF_FFFF & !(1 << 20);
/// `NSActivityLatencyCritical`.
pub const LATENCY_CRITICAL: u64 = 0xFF_0000_0000;

/// The NSActivityOptions the process should hold on top of Wine's own activity (0: none).
pub fn options(state: u32) -> u64 {
    if state & ST_APP_NAP != 0 {
        return 0;
    }
    let mut o = 0;
    if state & ST_AGENT != 0 {
        o |= USER_INITIATED_ALLOWING_IDLE_SLEEP;
    }
    if state & ST_FULLSCREEN != 0 && state & ST_HIDDEN == 0 {
        o |= LATENCY_CRITICAL | USER_INITIATED_ALLOWING_IDLE_SLEEP;
    }
    o
}

/// winemac.drv: the activity options for `state` (`ST_*` bits).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_appnap_options(state: u32) -> u64 {
    options(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_nap_setting_wins() {
        assert_eq!(options(ST_APP_NAP | ST_AGENT | ST_FULLSCREEN), 0);
    }

    #[test]
    fn regular_windowed_adds_nothing() {
        assert_eq!(options(0), 0);
        assert_eq!(options(ST_HIDDEN), 0);
    }

    #[test]
    fn agent_opts_out_of_app_nap() {
        assert_eq!(options(ST_AGENT), USER_INITIATED_ALLOWING_IDLE_SLEEP);
        assert_eq!(
            options(ST_AGENT | ST_HIDDEN),
            USER_INITIATED_ALLOWING_IDLE_SLEEP
        );
    }

    #[test]
    fn fullscreen_is_latency_critical_until_hidden() {
        let lc = LATENCY_CRITICAL | USER_INITIATED_ALLOWING_IDLE_SLEEP;
        assert_eq!(options(ST_FULLSCREEN), lc);
        assert_eq!(options(ST_FULLSCREEN | ST_AGENT), lc);
        assert_eq!(options(ST_FULLSCREEN | ST_HIDDEN), 0);
        assert_eq!(
            options(ST_FULLSCREEN | ST_HIDDEN | ST_AGENT),
            USER_INITIATED_ALLOWING_IDLE_SLEEP
        );
    }

    #[test]
    fn foundation_values() {
        assert_eq!(USER_INITIATED_ALLOWING_IDLE_SLEEP, 0x00EF_FFFF);
    }
}
