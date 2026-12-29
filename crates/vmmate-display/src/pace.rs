//! Frame pacing to the virtual display's refresh (`VMMATE_SCREEN=...@<hz>`, default
//! 60 Hz): Direct3D `Present(sync_interval > 0)` and OpenGL `SwapBuffers` with a swap
//! interval > 0 show at most one frame per `interval` refreshes, like a vsynced swap chain
//! on Windows. An app that relies on vsync for its frame rate blocks in the present
//! instead of spinning (headless, there is no display to wait for otherwise).

use std::time::{Duration, Instant};

/// Sleeps `d` on a timer macOS does not coalesce: `std::thread::sleep`
/// (nanosleep) wakes ~10 % late on macOS (+1.8..+4 ms for 16 ms under Rosetta), which
/// put that much jitter on every paced frame. A one-shot kqueue timer with
/// `NOTE_CRITICAL` is late by ~0.03 ms. Other targets (host tests elsewhere) sleep.
pub(crate) fn precise_sleep(d: Duration) {
    #[cfg(target_os = "macos")]
    {
        let end = Instant::now() + d;
        loop {
            let now = Instant::now();
            if now >= end {
                return;
            }
            let us = (end - now).as_micros().max(1).min(i64::MAX as u128) as isize;
            if !kq_timer(us) {
                std::thread::sleep(end - now);
                return;
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    std::thread::sleep(d);
}

/// One sleep of `us` on the calling thread's own kqueue `NOTE_CRITICAL` timer: one `kevent` a
/// sleep instead of `kqueue` + `kevent` + `close`. False when the thread
/// has no kqueue (or is exiting) or the wait failed; an EINTR counts as a short sleep.
#[cfg(target_os = "macos")]
fn kq_timer(us: isize) -> bool {
    struct Kq(i32);
    impl Drop for Kq {
        fn drop(&mut self) {
            if self.0 >= 0 {
                // SAFETY: our own descriptor.
                unsafe { libc::close(self.0) };
            }
        }
    }
    thread_local! {
        // SAFETY: plain libc call.
        static KQ: Kq = Kq(unsafe { libc::kqueue() });
    }
    KQ.try_with(|k| {
        if k.0 < 0 {
            return false;
        }
        // SAFETY: all-zero kevents are valid; one change and one event slot, both ours.
        unsafe {
            let mut ev: libc::kevent = std::mem::zeroed();
            ev.ident = 1;
            ev.filter = libc::EVFILT_TIMER;
            ev.flags = libc::EV_ADD | libc::EV_ONESHOT;
            ev.fflags = libc::NOTE_USECONDS | libc::NOTE_CRITICAL;
            ev.data = us;
            let mut out: libc::kevent = std::mem::zeroed();
            let n = libc::kevent(k.0, &ev, 1, &mut out, 1, std::ptr::null());
            n == 1 || (n < 0 && *libc::__error() == libc::EINTR)
        }
    })
    .unwrap_or(false)
}

/// Paces one swap chain / GL drawable.
pub(crate) struct Pacer {
    /// When the last paced frame was due.
    last: Option<Instant>,
    period: Duration,
}

impl Default for Pacer {
    fn default() -> Self {
        Pacer::with_refresh(crate::screen_refresh())
    }
}

/// Longest wait, in refreshes (DXGI allows sync intervals 1..=4; GL allows any, but a
/// larger one only slows an app that asked for it).
const MAX_INTERVAL: u32 = 4;

impl Pacer {
    pub(crate) fn with_refresh(hz: u32) -> Pacer {
        Pacer {
            last: None,
            period: Duration::from_nanos(1_000_000_000 / u64::from(hz.max(1))),
        }
    }

    /// One refresh: the real display's with `VMMATE_VSYNC=real` (VS1), else the virtual one's.
    #[cfg_attr(
        not(feature = "gpu"),
        allow(dead_code, reason = "only the gpu feature's Vulkan frame output asks")
    )]
    pub(crate) fn refresh(&self) -> Duration {
        real_grid(Instant::now()).map_or(self.period, |(v, _)| {
            Duration::from_nanos(v.period_fp >> vmmate_gpucmd::vsync::PERIOD_FRAC_BITS)
        })
    }

    /// Sleeps (with `sleep`) until the next frame is due: `interval` refreshes after the
    /// previous paced one. Interval 0 presents immediately; a late frame is due at once
    /// (no burst to catch up). With `VMMATE_VSYNC=real` (VS1) the refreshes are the real
    /// display's: its period, and the due time snapped to its nearest vblank ([`snap`]).
    pub(crate) fn pace(&mut self, interval: u32, now: Instant, sleep: impl FnOnce(Duration)) {
        if interval == 0 {
            return;
        }
        let grid = real_grid(now);
        let refresh = grid.map_or(self.period, |(v, _)| {
            Duration::from_nanos(v.period_fp >> vmmate_gpucmd::vsync::PERIOD_FRAC_BITS)
        });
        let period = refresh * interval.min(MAX_INTERVAL);
        let due = match self.last {
            Some(last) if last + period > now => last + period,
            _ => now,
        };
        let due = grid.map_or(due, |(v, now_c)| snap(&v, now, now_c, due));
        if due > now {
            sleep(due - now);
        }
        self.last = Some(due);
    }
}

/// The real display's vblank grid and the continuous-clock instant matching `now` (VS1,
/// `VMMATE_VSYNC=real`), after telling the display link a paced frame is on its way; None when
/// off, without the executor (no `gpu` feature), or without a fresh vblank. The two clocks are
/// read back to back, then moved back by the time since `now`.
#[cfg(feature = "gpu")]
fn real_grid(now: Instant) -> Option<(vmmate_gpucmd::vsync::VBlank, u64)> {
    if !vmmate_gpu::vsync::real() {
        return None;
    }
    vmmate_gpu::vsync::demand();
    let v = vmmate_gpu::vsync::snapshot()?;
    let c = vmmate_gpu::vsync::continuous_now_ns();
    let since = Instant::now().saturating_duration_since(now).as_nanos();
    Some((v, c.saturating_sub(since.min(u64::MAX as u128) as u64)))
}

#[cfg(not(feature = "gpu"))]
fn real_grid(_now: Instant) -> Option<(vmmate_gpucmd::vsync::VBlank, u64)> {
    None
}

/// `due` (an `Instant`, read at `now` = `now_c` on the continuous clock) moved to the real
/// vblank nearest to it, never before `now`. Nearest, not the first one at or after it: the
/// previous due already sits on a vblank, so a few microseconds of jitter would otherwise flip a
/// frame between the next vblank and the one after (half a period of hysteresis).
fn snap(v: &vmmate_gpucmd::vsync::VBlank, now: Instant, now_c: u64, due: Instant) -> Instant {
    let ahead = due
        .saturating_duration_since(now)
        .as_nanos()
        .min(u64::MAX as u128) as u64;
    let target = v.nearest(now_c.saturating_add(ahead)).max(now_c);
    now + Duration::from_nanos(target - now_c)
}

/// [`precise_sleep`] of a SwapBuffers pacing wait, its time handed to `count` as
/// `pw_pace_ns` when `on` (the boundary counters are on; no clock read otherwise).
pub(crate) fn paced_sleep(d: Duration, on: bool, count: impl FnOnce(usize, u64)) {
    let t = on.then(Instant::now);
    precise_sleep(d);
    if let Some(t) = t {
        count(
            vmmate_bstats::col::PW_PACE_NS,
            t.elapsed().as_nanos() as u64,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CNT1: GL pacing sleeps count into `pw_pace_ns` when counting is on, never otherwise.
    #[test]
    fn paced_sleep_counts_its_time_when_on() {
        let d = Duration::from_millis(2);
        let mut got = Vec::new();
        paced_sleep(d, true, |c, n| got.push((c, n)));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, vmmate_bstats::col::PW_PACE_NS);
        assert!(got[0].1 >= d.as_nanos() as u64, "{got:?}");
        paced_sleep(d, false, |_, _| panic!("counted while off"));
    }

    #[test]
    fn real_vblanks_snap_the_due_time_to_the_nearest_one() {
        use vmmate_gpucmd::vsync::VBlank;
        let v = VBlank {
            period_fp: VBlank::period_fp_from_secs(1, 60).unwrap(),
            last_ns: 1_000_000_000,
            max_hz: 60,
        };
        let now = Instant::now();
        // now is 3 ms after the real vblank at 1 s
        let now_c = 1_003_000_000;
        let us = Duration::from_micros;
        // due 13.7 ms from now: the next vblank (13.666 ms away)
        assert_eq!(
            snap(&v, now, now_c, now + us(13_700)),
            now + Duration::from_nanos(13_666_666)
        );
        // jitter either side of that vblank lands on it
        assert_eq!(
            snap(&v, now, now_c, now + us(13_600)),
            now + Duration::from_nanos(13_666_666)
        );
        // a due before half a period after now's vblank: never in the past
        assert_eq!(snap(&v, now, now_c, now), now);
        assert_eq!(snap(&v, now, now_c, now + us(5_000)), now);
        // well past it: the one after
        assert_eq!(
            snap(&v, now, now_c, now + us(25_000)),
            now + Duration::from_nanos(30_333_333)
        );
    }

    #[test]
    fn pacer_limits_vsynced_presents_to_the_refresh_rate() {
        let refresh = Duration::from_nanos(16_666_666);
        let t0 = Instant::now();
        let mut p = Pacer::with_refresh(60);
        let mut slept = Vec::new();
        let ms = Duration::from_millis;
        p.pace(0, t0, |d| slept.push(d)); // interval 0: never waits
        p.pace(1, t0, |d| slept.push(d)); // first paced frame: due now
        assert!(slept.is_empty());
        p.pace(1, t0 + ms(2), |d| slept.push(d)); // 2 ms later: wait for the refresh
        assert_eq!(slept, vec![refresh - ms(2)]);
        slept.clear();
        // Late (a slow frame): due now, no burst to catch up.
        p.pace(1, t0 + ms(100), |d| slept.push(d));
        assert!(slept.is_empty());
        // Interval 2: every other refresh; above 4 counts as 4.
        p.pace(2, t0 + ms(100), |d| slept.push(d));
        p.pace(9, t0 + ms(100), |d| slept.push(d));
        assert_eq!(slept, vec![refresh * 2, refresh * 6]);
    }

    #[test]
    fn precise_sleep_is_never_early_and_rarely_late() {
        // Never early holds for every sleep. Lateness is the timer's (coalescing: nanosleep
        // is ~1 ms late for 10 ms) plus the scheduler's (a loaded host delays any wakeup by
        // milliseconds), so judge the timer by its best round of 9: under load at least one
        // round's median stays under 1 ms, which nanosleep's ~10 % slack never does. Rounds go
        // on for up to 10 s, not a fixed 8 (0.8 s): a check.sh run phase keeps every core busy
        // for longer than that at times, which fails the test while the timer is fine.
        let mut best = Duration::MAX;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            let mut late = Vec::new();
            for _ in 0..9 {
                let t = Instant::now();
                precise_sleep(Duration::from_millis(10));
                let e = t.elapsed();
                assert!(e >= Duration::from_millis(10), "woke early: {e:?}");
                late.push(e - Duration::from_millis(10));
            }
            late.sort();
            best = best.min(late[4]);
            if best < Duration::from_millis(1) {
                return;
            }
        }
        panic!("median late {best:?} in the best round of 10 s");
    }

    #[test]
    fn pacer_follows_the_screen_refresh_rate() {
        let t0 = Instant::now();
        let mut p = Pacer::with_refresh(120);
        let mut slept = Vec::new();
        p.pace(1, t0, |d| slept.push(d));
        p.pace(1, t0, |d| slept.push(d));
        assert_eq!(slept, vec![Duration::from_nanos(8_333_333)]);
    }
}
