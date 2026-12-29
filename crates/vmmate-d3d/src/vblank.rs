//! The virtual display's refresh clock and per-swap-chain frame pacing.
//!
//! Platform independent and clock-injected: every call takes `now` in nanoseconds of one
//! monotonic clock (the COM layer passes QueryPerformanceCounter time, so the vblank grid
//! is the same for every swap chain and output, and frame statistics are QPC values).
//! Nothing here sleeps or spins; callers sleep until the instants it returns.
//!
//! Model (what a real flip-model display does, without a display):
//! - vblanks happen at every multiple of the refresh period (`count * period`);
//! - a `Present(sync >= 1)` queues a frame that is shown at the first vblank after the
//!   present, and at least `sync` vblanks after the previously queued frame;
//!   `Present(0)` is shown at once (it replaces whatever was queued);
//! - a frame stays queued until its vblank has passed; at most `max_latency` frames are
//!   queued: a present that finds the queue full waits until the oldest one is shown
//!   (that is how a swap chain throttles an app to the refresh rate at no CPU cost);
//! - a frame-latency waitable object is signalled while the queue has room.
//!
//! The clock (VS1, docs/designs/display-vsync.md): by default the virtual grid above. With
//! `VMMATE_VSYNC=real` the COM layer feeds a [`PhaseLock`] the real display's vblanks (the
//! executor's display link, through the ring) and every pacer runs on the locked clock: the
//! same model, anchored on a real vblank with the display's real period. Re-anchoring keeps
//! the vblank count continuous, so frames already queued keep their vblank numbers.

use std::cell::Cell;
use std::collections::VecDeque;
use vmmate_gpucmd::vsync::{PERIOD_FRAC_BITS, VBlank};
use vmmate_upscale::profile::fg;

/// Default refresh rate of the virtual display.
pub const DEFAULT_HZ: u32 = 60;
/// DXGI's default maximum frame latency (IDXGIDevice1).
pub const DEFAULT_MAX_LATENCY: u32 = 3;

/// LQ1 (docs/designs/frame-latency.md): GPU frames in flight follow DXGI's rules for
/// waitable swap chains and D3D9Ex ([`gpu_frames`], [`d3d9ex_gpu_frames`]). Read once.
pub fn lq1() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        use vmmate_gpucmd::latency::{ENV, Mode};
        lq1_bounds(Mode::parse(vmmate_brand::var(ENV).ok().as_deref()))
    })
}

/// Whether `VMMATE_FRAME_LATENCY`'s mode changes the d3d-side bounds: only adaptive (`1`)
/// and depth 3 (`3`); `2` stays a pure executor-depth arm, identical to off.
pub fn lq1_bounds(mode: vmmate_gpucmd::latency::Mode) -> bool {
    use vmmate_gpucmd::latency::{DEEP_DEPTH, Mode};
    matches!(mode, Mode::Adaptive | Mode::Fixed(DEEP_DEPTH))
}

/// The least GPU frames a waitable swap chain gets with LQ1. Deliberately above DXGI's 1:
/// between the app and the GPU we have a ring, the executor's encode and a fence round trip
/// that Windows has not, so latency 1 would serialise the app with all of them and cost
/// FPS on engines that keep the default (docs/designs/frame-latency.md §2).
pub const WAITABLE_MIN_GPU_FRAMES: u32 = 2;

/// Frames a Present may leave in flight on the GPU: the swap chain's own maximum frame
/// latency (`chain`, Some for a waitable swap chain; at least [`WAITABLE_MIN_GPU_FRAMES`])
/// with LQ1 on, since DXGI ignores the device's latency for those; the device's otherwise.
pub fn gpu_frames(device: u32, chain: Option<u32>, lq1: bool) -> u32 {
    match chain {
        Some(n) if lq1 => n.clamp(WAITABLE_MIN_GPU_FRAMES, MAX_FRAME_LATENCY),
        _ => device,
    }
}

/// D3D9Ex's GPU frames with LQ1 on: its `SetMaximumFrameLatency` value (0: the default 3),
/// with the same floor as waitable swap chains, for the same reason.
pub fn d3d9ex_gpu_frames(set: u32) -> u32 {
    match set {
        0 => DEFAULT_MAX_LATENCY,
        n => n.clamp(WAITABLE_MIN_GPU_FRAMES, MAX_FRAME_LATENCY),
    }
}
/// DXGI accepts maximum frame latencies 1..=16.
pub const MAX_FRAME_LATENCY: u32 = 16;

/// `<w>x<h>[@<hz>]` -> the refresh rate (`VMMATE_SCREEN`), clamped to 24..=240 Hz.
pub fn refresh_from_screen_spec(spec: Option<&str>) -> u32 {
    spec.and_then(|s| s.split_once('@'))
        .and_then(|(_, hz)| hz.trim().parse::<u32>().ok())
        .map_or(DEFAULT_HZ, |hz| hz.clamp(24, 240))
}

/// A display's refresh clock: vblank `base_count` at `base_time`, then one every `num / den`
/// ns. [`VBlankClock::new`] is the virtual display's grid (vblank `n` at `n * 1e9 / hz`);
/// [`VBlankClock::locked`] anchors one on a real vblank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VBlankClock {
    num: u64,
    den: u64,
    base_time: u64,
    base_count: u64,
}

impl VBlankClock {
    pub fn new(hz: u32) -> Self {
        Self {
            num: 1_000_000_000,
            den: u64::from(hz.max(1)),
            base_time: 0,
            base_count: 0,
        }
    }
    /// A clock whose vblank `count` happens at `vblank` and whose period is `period_fp`
    /// (2^-16 ns, [`VBlank::period_fp`]; clamped to 1 ns..=1 s, so no product overflows).
    pub fn locked(period_fp: u64, vblank: u64, count: u64) -> Self {
        Self {
            num: period_fp.clamp(1 << PERIOD_FRAC_BITS, 1_000_000_000 << PERIOD_FRAC_BITS),
            den: 1 << PERIOD_FRAC_BITS,
            base_time: vblank,
            base_count: count,
        }
    }
    /// The refresh rate, rounded to whole Hz (exactly `hz` for [`VBlankClock::new`]).
    pub fn hz(&self) -> u32 {
        let n = self.num as u128;
        ((1_000_000_000u128 * self.den as u128 + n / 2) / n).clamp(1, u32::MAX as u128) as u32
    }
    /// The period in 2^-16 ns.
    pub fn period_fp(&self) -> u64 {
        ((self.num as u128) << PERIOD_FRAC_BITS)
            .div_ceil(self.den as u128)
            .min(u64::MAX as u128) as u64
    }
    /// The vblank count at `now`: how many vblanks have happened since the clock's epoch.
    pub fn count_at(&self, now: u64) -> u64 {
        // floor((now - base) / period), exact (no accumulated rounding of the period).
        let (num, den) = (self.num as u128, self.den as u128);
        if now >= self.base_time {
            let k = (now - self.base_time) as u128 * den / num;
            self.base_count
                .saturating_add(k.min(u64::MAX as u128) as u64)
        } else {
            let k = ((self.base_time - now) as u128 * den).div_ceil(num);
            self.base_count
                .saturating_sub(k.min(u64::MAX as u128) as u64)
        }
    }
    /// The instant of vblank number `count`.
    pub fn time_of(&self, count: u64) -> u64 {
        // ceil after the anchor and floor before it, so that count_at(time_of(c)) == c.
        let (num, den) = (self.num as u128, self.den as u128);
        if count >= self.base_count {
            let d = ((count - self.base_count) as u128 * num).div_ceil(den);
            self.base_time
                .saturating_add(d.min(u64::MAX as u128) as u64)
        } else {
            let d = (self.base_count - count) as u128 * num / den;
            self.base_time
                .saturating_sub(d.min(u64::MAX as u128) as u64)
        }
    }
    /// The first vblank strictly after `now` (what IDXGIOutput::WaitForVBlank waits for).
    pub fn next_after(&self, now: u64) -> u64 {
        self.time_of(self.count_at(now) + 1)
    }
}

/// The shortest `WaitForVBlank` that every caller takes for a refresh (ns). Qt 6's refresh
/// thread (`QDxgiVSyncThread::run` in qtbase) takes a wait of 1 ms or less for "no refresh".
pub const MIN_WAIT_NS: u64 = 1_100_000;
/// This many waits in a row may be shorter than [`MIN_WAIT_NS`]; the next one lasts that long.
pub const SHORT_WAITS: u32 = 8;

/// When a thread's `IDXGIOutput::WaitForVBlank` calls end: at the display's next vblank,
/// except after a run of short waits.
///
/// After a wait it takes for "no refresh", Qt 6's refresh thread reports none and sleeps for the
/// whole milliseconds of a refresh (16 of 16.67 ms at 60 Hz, 8 of 8.33 ms at 120 Hz). It is then
/// back less than 1 ms before a vblank, waits too short again, and can go on like that for good
/// while its program never draws. One wait of [`MIN_WAIT_NS`] ends just after the vblank, so the
/// next one is a whole refresh. A minimum on every wait would break the loop too, but would take
/// refreshes from a program whose frame needs almost a whole one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VBlankWait {
    short: u32,
}

impl VBlankWait {
    pub const fn new() -> Self {
        Self { short: 0 }
    }
    /// When a wait that starts at `now` ends: never before the next vblank, and at most
    /// [`MIN_WAIT_NS`] after it.
    pub fn wake(&mut self, clock: &VBlankClock, now: u64) -> u64 {
        let next = clock.next_after(now);
        if next.saturating_sub(now) >= MIN_WAIT_NS {
            self.short = 0;
            return next;
        }
        if self.short < SHORT_WAITS {
            self.short += 1;
            return next;
        }
        self.short = 0;
        next.max(now.saturating_add(MIN_WAIT_NS))
    }
}

/// [`VBlankWait::wake`] with the calling thread's own run of short waits: another thread's long
/// waits must not hide it.
pub fn thread_wake(clock: &VBlankClock, now: u64) -> u64 {
    thread_local! {
        static WAIT: Cell<VBlankWait> = const { Cell::new(VBlankWait::new()) };
    }
    WAIT.try_with(|w| {
        let mut wait = w.get();
        let t = wait.wake(clock, now);
        w.set(wait);
        t
    })
    .unwrap_or_else(|_| clock.next_after(now))
}

/// A real refresh is between these rates; a snapshot outside them is not a display.
const MIN_REAL_HZ: u64 = 20;
const MAX_REAL_HZ: u64 = 500;
/// The vblank estimate is re-anchored when it is off by more than this (ns): display-link
/// callback jitter stays below it; a real drift or a new phase does not.
pub const RELOCK_PHASE_NS: u64 = 100_000;
/// ... or when the period changed by more than 1 / RELOCK_PERIOD_PARTS (0.1 %).
const RELOCK_PERIOD_PARTS: u128 = 1000;
/// A snapshot older than this does not re-anchor a clock that is already real (the host's
/// display link stopped while nobody presented); the clock keeps its last real grid.
pub const STALE_NS: u64 = 10_000_000_000;
/// A last vblank further in the past than this, or more than two periods in the future, means
/// the host's clock is not this side's QPC (the mapping is broken): rejected.
pub const BROKEN_PAST_NS: u64 = 60_000_000_000;

/// What [`PhaseLock::observe`] did with a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    /// The clock stays (the snapshot agrees with it, or is stale).
    Kept,
    /// The clock was anchored on the snapshot; `first`: it was virtual until now.
    Locked { first: bool },
    /// The snapshot is not a usable vblank of this clock domain.
    Rejected(Reject),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    /// The period is not a display's (outside 20..=500 Hz).
    Period,
    /// The vblank is in the future by more than two periods.
    Future,
    /// The vblank is older than [`BROKEN_PAST_NS`].
    Past,
}

/// Locks a [`VBlankClock`] to the real display's vblanks (VS1). Starts as the virtual clock
/// (what every Present uses until the first real vblank arrives, and for good when none does).
#[derive(Clone, Copy, Debug)]
pub struct PhaseLock {
    clock: VBlankClock,
    real: bool,
}

impl PhaseLock {
    pub fn new(virtual_clock: VBlankClock) -> Self {
        Self {
            clock: virtual_clock,
            real: false,
        }
    }
    pub fn clock(&self) -> VBlankClock {
        self.clock
    }
    /// Whether the clock is locked to a real display.
    pub fn is_real(&self) -> bool {
        self.real
    }
    /// Takes the host's latest vblank `v` (times on this side's clock) at `now`.
    pub fn observe(&mut self, v: VBlank, now: u64) -> Observed {
        let period_ns = v.period_fp >> PERIOD_FRAC_BITS;
        if !(1_000_000_000 / MAX_REAL_HZ..=1_000_000_000 / MIN_REAL_HZ).contains(&period_ns) {
            return Observed::Rejected(Reject::Period);
        }
        if v.last_ns > now.saturating_add(2 * period_ns) {
            return Observed::Rejected(Reject::Future);
        }
        let age = now.saturating_sub(v.last_ns);
        if age > BROKEN_PAST_NS {
            return Observed::Rejected(Reject::Past);
        }
        if self.real && (age > STALE_NS || !self.differs(v)) {
            return Observed::Kept;
        }
        self.clock = self.relock(v, now);
        let first = !self.real;
        self.real = true;
        Observed::Locked { first }
    }
    /// The vblanks of this clock just before (or at) and just after `t`.
    fn around(&self, t: u64) -> (u64, u64, u64) {
        let k = self.clock.count_at(t);
        (
            k,
            self.clock.time_of(k),
            self.clock.time_of(k.saturating_add(1)),
        )
    }
    /// Whether `v`'s period or phase is off this clock's by more than the thresholds.
    fn differs(&self, v: VBlank) -> bool {
        let cur = self.clock.period_fp() as u128;
        if cur.abs_diff(v.period_fp as u128) * RELOCK_PERIOD_PARTS > cur {
            return true;
        }
        let (_, before, after) = self.around(v.last_ns);
        // abs_diff: at the clock's ends count_at saturates, so `before` may lie after `last_ns`
        let err = before.abs_diff(v.last_ns).min(after.abs_diff(v.last_ns));
        err > RELOCK_PHASE_NS
    }
    /// A clock with `v`'s period anchored on `v.last_ns`, numbered on from this one: the anchor
    /// takes the count of this clock's vblank nearest to it, and never a count that would make
    /// the count at `now` go backwards.
    fn relock(&self, v: VBlank, now: u64) -> VBlankClock {
        let (k, before, after) = self.around(v.last_ns);
        let nearest = if after.abs_diff(v.last_ns) < before.abs_diff(v.last_ns) {
            k.saturating_add(1)
        } else {
            k
        };
        let mut n = VBlankClock::locked(v.period_fp, v.last_ns, nearest);
        // continuous at `now`: never back, and at most one vblank ahead (an old first snapshot
        // at another rate would otherwise jump the count by its age times the rate change)
        let (old, new) = (self.clock.count_at(now), n.count_at(now));
        if new < old {
            n.base_count = n.base_count.saturating_add(old - new);
        } else if new > old.saturating_add(1) {
            n.base_count = n.base_count.saturating_sub(new - old - 1);
        }
        n
    }
}

/// One queued (not yet shown) frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frame {
    present: u32,
    vblank: u64,
}

/// What a Present must do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    /// The queue is full: wait until this instant, then present again.
    WaitUntil(u64),
    /// The frame is queued; it is shown at vblank `vblank` (its time: `time_of`).
    Queued { present: u32, vblank: u64 },
}

/// Frame statistics (DXGI_FRAME_STATISTICS without the GPU time).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The last present that has been shown (0: none yet).
    pub present_count: u32,
    /// The vblank count at which it was shown.
    pub present_refresh_count: u64,
    /// The last vblank that has happened, and its instant.
    pub sync_refresh_count: u64,
    pub sync_time: u64,
}

/// Frame pacing of one swap chain.
#[derive(Clone, Debug)]
pub struct FramePacer {
    clock: VBlankClock,
    max_latency: u32,
    queue: VecDeque<Frame>,
    /// Every Present (IDXGISwapChain::GetLastPresentCount).
    presents: u32,
    /// The last frame shown.
    shown: Option<Frame>,
    /// The vblank of the last frame queued with sync >= 1 (spacing for sync intervals).
    last_vblank: Option<u64>,
    /// Performance mode interp's app-side limiter ([`fg_pace`]).
    limiter: fg::Limiter,
    /// The frame this Present queued (vblank, sync), slept after once it is recorded.
    fg_queued: Option<(u64, u32)>,
}

/// Performance mode interp's app-side limiter switches (B6 `VMMATE_PERFMODE_LATENCY=jit`,
/// B7 `VMMATE_PERFMODE_CAP=half`): Some when interp is on and either is.
pub fn fg_pace() -> Option<fg::Fg> {
    let f = fg::Fg::current();
    (vmmate_upscale::profile::Perf::current().mode.generates() && (f.jit || f.cap)).then_some(f)
}

impl FramePacer {
    pub fn new(clock: VBlankClock, max_latency: u32) -> Self {
        Self {
            clock,
            max_latency: max_latency.clamp(1, MAX_FRAME_LATENCY),
            queue: VecDeque::new(),
            presents: 0,
            shown: None,
            last_vblank: None,
            limiter: fg::Limiter::new(),
            fg_queued: None,
        }
    }
    /// The Present's frame was queued for `vblank` with `sync` (B6: slept after it is recorded).
    pub fn fg_queued(&mut self, vblank: u64, sync: u32) {
        self.fg_queued = Some((vblank, sync));
    }
    /// The frame queued by this Present, once ([`Self::fg_queued`]).
    pub fn fg_take_queued(&mut self) -> Option<(u64, u32)> {
        self.fg_queued.take()
    }
    /// A Present entered at `now` with the limiter on (B6/B7): the sync interval to pace it
    /// with (2 while the cadence cap holds) and, under `jit`, one frame queued at most.
    pub fn fg_enter(&mut self, f: &fg::Fg, now: u64, sync: u32) -> u32 {
        self.limiter.enter(now);
        if f.jit {
            self.set_max_latency(1);
        }
        self.limiter
            .sync(f, sync, self.clock.period_fp() >> PERIOD_FRAC_BITS)
    }
    /// B6: after a frame was queued for `vblank` with `sync` at `now`, until when the Present
    /// sleeps so that the next frame starts just in time (at most one slot).
    pub fn fg_wake(&self, f: &fg::Fg, now: u64, vblank: u64, sync: u32) -> Option<u64> {
        let slots = u64::from(sync.max(1));
        let next_due = self.clock.time_of(vblank + slots);
        let max = (self.clock.period_fp() >> PERIOD_FRAC_BITS).saturating_mul(slots);
        self.limiter.wake_at(f, now, next_due, max)
    }
    /// The Present returns at `now` after the limiter slept `slept` ns of it.
    pub fn fg_exit(&mut self, now: u64, slept: u64) {
        self.limiter.exit(now, slept);
    }
    /// The limiter's total sleep, ns (`fg_sleep_ms`), and whether the cap holds now.
    pub fn fg_stats(&self) -> (u64, bool) {
        (self.limiter.slept_ns(), self.limiter.capped())
    }
    pub fn clock(&self) -> VBlankClock {
        self.clock
    }
    /// Moves the pacer to `clock` (the display's current clock, VS1). Queued frames keep their
    /// vblank numbers, which a [`PhaseLock`] keeps continuous across re-anchoring.
    pub fn set_clock(&mut self, clock: VBlankClock) {
        self.clock = clock;
    }
    pub fn max_latency(&self) -> u32 {
        self.max_latency
    }
    pub fn set_max_latency(&mut self, n: u32) {
        self.max_latency = n.clamp(1, MAX_FRAME_LATENCY);
    }
    pub fn presents(&self) -> u32 {
        self.presents
    }
    /// Frames queued and not yet shown at `now`.
    pub fn queued(&mut self, now: u64) -> usize {
        self.retire(now);
        self.queue.len()
    }
    /// Moves frames whose vblank has passed to "shown".
    fn retire(&mut self, now: u64) {
        let count = self.clock.count_at(now);
        while let Some(f) = self.queue.front().copied() {
            if f.vblank > count {
                break;
            }
            self.queue.pop_front();
            self.shown = Some(f);
        }
    }
    /// The instant from which another frame can be queued (`<= now`: right away).
    pub fn room_at(&mut self, now: u64) -> u64 {
        self.retire(now);
        let max = self.max_latency as usize;
        if self.queue.len() < max {
            return now;
        }
        // The queue drains in order: room once the (len - max)-th oldest frame is shown.
        self.clock
            .time_of(self.queue[self.queue.len() - max].vblank)
    }
    /// A Present with sync interval `sync` (0..=4) at `now`. `block`: whether this Present
    /// waits for room (false for swap chains created with
    /// DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, which pace on that object).
    pub fn present(&mut self, now: u64, sync: u32, block: bool) -> Pace {
        self.retire(now);
        let count = self.clock.count_at(now);
        if sync == 0 {
            // Shown immediately: replaces whatever was queued (no tearing to model).
            self.presents = self.presents.wrapping_add(1);
            self.queue.clear();
            self.last_vblank = None;
            self.shown = Some(Frame {
                present: self.presents,
                vblank: count,
            });
            return Pace::Queued {
                present: self.presents,
                vblank: count,
            };
        }
        if block {
            let room = self.room_at(now);
            if room > now {
                return Pace::WaitUntil(room);
            }
        }
        let mut vblank = count + 1;
        if let Some(last) = self.last_vblank {
            vblank = vblank.max(last + sync.min(4) as u64);
        }
        self.presents = self.presents.wrapping_add(1);
        self.queue.push_back(Frame {
            present: self.presents,
            vblank,
        });
        self.last_vblank = Some(vblank);
        Pace::Queued {
            present: self.presents,
            vblank,
        }
    }
    pub fn stats(&mut self, now: u64) -> Stats {
        self.retire(now);
        let sync = self.clock.count_at(now);
        let (present_count, present_refresh_count) =
            self.shown.map_or((0, 0), |f| (f.present, f.vblank));
        Stats {
            present_count,
            present_refresh_count,
            sync_refresh_count: sync,
            sync_time: self.clock.time_of(sync),
        }
    }
}

/// M-VS1's phase measure: how far the vblank `sync_ns` the app is told (frame statistics'
/// SyncQPCTime, in ns) lies from the display's vblank grid (`last_ns` + k * `period_ns`),
/// folded into [-period / 2, period / 2). 0 for a zero period.
pub fn skew_ns(sync_ns: u64, last_ns: u64, period_ns: u64) -> i64 {
    if period_ns == 0 {
        return 0;
    }
    let p = i128::from(period_ns);
    let d = (i128::from(sync_ns) - i128::from(last_ns)).rem_euclid(p);
    (if d >= (p + 1) / 2 { d - p } else { d }) as i64
}

/// Running mean and standard deviation of skews (Welford), in ns.
#[derive(Clone, Copy)]
pub struct SkewStats {
    pub n: u64,
    mean: f64,
    m2: f64,
}

impl Default for SkewStats {
    fn default() -> SkewStats {
        SkewStats::new()
    }
}

impl SkewStats {
    pub const fn new() -> SkewStats {
        SkewStats {
            n: 0,
            mean: 0.0,
            m2: 0.0,
        }
    }
    pub fn add(&mut self, x: i64) {
        self.n += 1;
        let x = x as f64;
        let d = x - self.mean;
        self.mean += d / self.n as f64;
        self.m2 += d * (x - self.mean);
    }
    pub fn mean(&self) -> f64 {
        self.mean
    }
    pub fn sd(&self) -> f64 {
        if self.n < 2 {
            0.0
        } else {
            (self.m2 / (self.n - 1) as f64).sqrt()
        }
    }
}

#[cfg(test)]
mod skew_tests {
    use super::*;

    #[test]
    fn skew_folds_onto_the_grid() {
        let p = 16_666_667;
        assert_eq!(skew_ns(1_000, 1_000, p), 0);
        assert_eq!(skew_ns(1_000 + 5 * p + 300, 1_000, p), 300);
        assert_eq!(skew_ns(1_000 + 5 * p - 300, 1_000, p), -300);
        assert_eq!(skew_ns(0, 1_000 + 3 * p, p), -1_000);
        assert_eq!(skew_ns(p / 2 + 1, 0, p), (p / 2 + 1) as i64 - p as i64);
        assert_eq!(skew_ns(u64::MAX, 0, p), skew_ns(u64::MAX % p, 0, p));
        assert_eq!(skew_ns(5, 9, 0), 0);
        for (s, l) in [(0u64, u64::MAX), (u64::MAX, 7), (123_456_789, 987_654_321)] {
            let k = skew_ns(s, l, p);
            assert!(
                -(p as i64) / 2 <= k && k < (p as i64 + 1) / 2,
                "{s} {l} {k}"
            );
        }
    }

    #[test]
    fn skew_stats_mean_and_sd() {
        let mut s = SkewStats::new();
        assert_eq!((s.n, s.sd()), (0, 0.0));
        for x in [2, 4, 4, 4, 5, 5, 7, 9] {
            s.add(x);
        }
        assert_eq!(s.mean(), 5.0);
        assert!((s.sd() - 2.138_089_935).abs() < 1e-6);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn screen_spec_refresh() {
        assert_eq!(refresh_from_screen_spec(None), 60);
        assert_eq!(refresh_from_screen_spec(Some("1920x1080")), 60);
        assert_eq!(refresh_from_screen_spec(Some("1920x1080@120")), 120);
        assert_eq!(refresh_from_screen_spec(Some("1920x1080@ 75 ")), 75);
        assert_eq!(refresh_from_screen_spec(Some("1920x1080@1000")), 240);
        assert_eq!(refresh_from_screen_spec(Some("1920x1080@x")), 60);
    }

    #[test]
    fn clock_grid_is_exact_and_consistent() {
        let c = VBlankClock::new(60);
        assert_eq!(c.count_at(0), 0);
        assert_eq!(c.time_of(1), 16_666_667);
        assert_eq!(c.time_of(60), 1_000_000_000);
        for n in [0u64, 1, 59, 60, 61, 3_600_000, 1 << 40] {
            let t = c.time_of(n);
            assert_eq!(c.count_at(t), n, "count_at(time_of({n}))");
            assert_eq!(c.count_at(t.saturating_sub(1)), n.saturating_sub(1).min(n));
        }
        // An hour of vblanks has no drift.
        assert_eq!(c.count_at(3600 * 1_000_000_000), 216_000);
    }

    #[test]
    fn next_vblank_is_strictly_after_now() {
        let c = VBlankClock::new(60);
        assert_eq!(c.next_after(0), c.time_of(1));
        assert_eq!(c.next_after(c.time_of(1) - 1), c.time_of(1));
        // Exactly on a vblank: the next one.
        assert_eq!(c.next_after(c.time_of(1)), c.time_of(2));
        // A wait from anywhere inside a period lasts at most one period.
        let p = c.time_of(1);
        for now in (0..10 * p).step_by(997_331) {
            let w = c.next_after(now) - now;
            assert!(w > 0 && w <= p, "now {now}: wait {w}");
        }
        assert_eq!(VBlankClock::new(120).next_after(0), 8_333_334);
    }

    #[test]
    fn presents_queue_up_to_max_latency_then_wait_for_vblanks() {
        let c = VBlankClock::new(60);
        let mut p = FramePacer::new(c, 3);
        let t0 = 5 * MS; // inside period 0
        assert_eq!(
            p.present(t0, 1, true),
            Pace::Queued {
                present: 1,
                vblank: 1
            }
        );
        assert_eq!(
            p.present(t0, 1, true),
            Pace::Queued {
                present: 2,
                vblank: 2
            }
        );
        assert_eq!(
            p.present(t0, 1, true),
            Pace::Queued {
                present: 3,
                vblank: 3
            }
        );
        // Full: the 4th waits until frame 1 is shown (vblank 1).
        assert_eq!(p.present(t0, 1, true), Pace::WaitUntil(c.time_of(1)));
        let t1 = c.time_of(1);
        assert_eq!(p.queued(t1), 2);
        assert_eq!(
            p.present(t1, 1, true),
            Pace::Queued {
                present: 4,
                vblank: 4
            }
        );
        // An app that renders instantly is throttled to one frame per vblank.
        let mut now = t1;
        for i in 5..100u32 {
            let mut waits = 0;
            loop {
                match p.present(now, 1, true) {
                    Pace::WaitUntil(t) => {
                        assert!(t > now);
                        now = t;
                        waits += 1;
                    }
                    Pace::Queued { present, vblank } => {
                        assert_eq!(present, i);
                        assert_eq!(vblank, i as u64);
                        break;
                    }
                }
            }
            assert_eq!(waits, 1);
        }
        assert_eq!(c.count_at(now), 96);
    }

    #[test]
    fn sync_interval_spaces_frames() {
        let c = VBlankClock::new(60);
        let mut p = FramePacer::new(c, 3);
        assert_eq!(
            p.present(0, 2, true),
            Pace::Queued {
                present: 1,
                vblank: 1
            }
        );
        assert_eq!(
            p.present(0, 2, true),
            Pace::Queued {
                present: 2,
                vblank: 3
            }
        );
        assert_eq!(
            p.present(0, 4, true),
            Pace::Queued {
                present: 3,
                vblank: 7
            }
        );
        // A late present is shown at the next vblank, not in the past.
        let late = c.time_of(20) + 1;
        assert_eq!(
            p.present(late, 2, true),
            Pace::Queued {
                present: 4,
                vblank: 21
            }
        );
    }

    #[test]
    fn immediate_presents_never_wait_and_clear_the_queue() {
        let c = VBlankClock::new(60);
        let mut p = FramePacer::new(c, 1);
        assert_eq!(
            p.present(MS, 1, true),
            Pace::Queued {
                present: 1,
                vblank: 1
            }
        );
        for i in 2..10 {
            assert_eq!(
                p.present(MS, 0, true),
                Pace::Queued {
                    present: i,
                    vblank: 0
                }
            );
        }
        assert_eq!(p.queued(MS), 0);
        assert_eq!(p.stats(MS).present_count, 9);
    }

    #[test]
    fn waitable_swap_chains_do_not_block_in_present() {
        let c = VBlankClock::new(60);
        let mut p = FramePacer::new(c, 1);
        assert_eq!(p.room_at(MS), MS);
        assert!(matches!(
            p.present(MS, 1, false),
            Pace::Queued { vblank: 1, .. }
        ));
        // The waitable object is unsignalled until the frame is shown.
        assert_eq!(p.room_at(MS), c.time_of(1));
        assert!(matches!(
            p.present(MS, 1, false),
            Pace::Queued { vblank: 2, .. }
        ));
        assert_eq!(p.room_at(MS), c.time_of(2));
        // SetMaximumFrameLatency(2): room once one of the two is shown.
        p.set_max_latency(2);
        assert_eq!(p.room_at(MS), c.time_of(1));
        p.set_max_latency(1);
        // Once both are shown, room right away (signalled).
        assert_eq!(p.room_at(c.time_of(2)), c.time_of(2));
        assert_eq!(p.room_at(c.time_of(2) + 5), c.time_of(2) + 5);
        p.set_max_latency(0);
        assert_eq!(p.max_latency(), 1);
        p.set_max_latency(99);
        assert_eq!(p.max_latency(), 16);
    }

    #[test]
    fn waitable_chains_bound_gpu_frames_by_their_own_latency_with_lq1() {
        // off: the device's latency, waitable or not (today's behaviour)
        assert_eq!(gpu_frames(3, None, false), 3);
        assert_eq!(gpu_frames(3, Some(1), false), 3);
        // on: a waitable chain's own latency (DXGI ignores the device's there), at least 2
        assert_eq!(gpu_frames(3, Some(1), true), WAITABLE_MIN_GPU_FRAMES);
        assert_eq!(gpu_frames(1, Some(2), true), 2);
        assert_eq!(gpu_frames(3, Some(3), true), 3);
        assert_eq!(gpu_frames(1, Some(5), true), 5);
        assert_eq!(gpu_frames(2, None, true), 2);
        assert_eq!(gpu_frames(3, Some(0), true), WAITABLE_MIN_GPU_FRAMES);
        assert_eq!(gpu_frames(3, Some(99), true), MAX_FRAME_LATENCY);
        // D3D9Ex: the default 3, and the same floor
        assert_eq!(d3d9ex_gpu_frames(0), DEFAULT_MAX_LATENCY);
        assert_eq!(d3d9ex_gpu_frames(1), WAITABLE_MIN_GPU_FRAMES);
        assert_eq!(d3d9ex_gpu_frames(4), 4);
        assert_eq!(d3d9ex_gpu_frames(30), MAX_FRAME_LATENCY);
    }

    #[test]
    fn only_the_adaptive_and_depth_three_arms_change_the_d3d_bounds() {
        use vmmate_gpucmd::latency::Mode;
        assert!(!lq1_bounds(Mode::Off));
        assert!(!lq1_bounds(Mode::Fixed(2)));
        assert!(lq1_bounds(Mode::Fixed(3)));
        assert!(lq1_bounds(Mode::Adaptive));
    }

    #[test]
    fn frame_statistics_are_consistent() {
        let c = VBlankClock::new(60);
        let mut p = FramePacer::new(c, 3);
        let s = p.stats(MS);
        assert_eq!(
            (s.present_count, s.sync_refresh_count, s.sync_time),
            (0, 0, 0)
        );
        p.present(MS, 1, true);
        p.present(MS, 1, true);
        // Before vblank 1 nothing has been shown.
        assert_eq!(p.stats(c.time_of(1) - 1).present_count, 0);
        let s = p.stats(c.time_of(1));
        assert_eq!((s.present_count, s.present_refresh_count), (1, 1));
        assert_eq!((s.sync_refresh_count, s.sync_time), (1, c.time_of(1)));
        let s = p.stats(c.time_of(5) + 3);
        assert_eq!((s.present_count, s.present_refresh_count), (2, 2));
        assert_eq!((s.sync_refresh_count, s.sync_time), (5, c.time_of(5)));
        assert!(s.sync_refresh_count >= s.present_refresh_count);
        assert_eq!(p.presents(), 2);
    }

    fn snap(hz: u32, last_ns: u64) -> VBlank {
        VBlank {
            period_fp: VBlank::period_fp_from_secs(1, hz as i32).unwrap(),
            last_ns,
            max_hz: hz,
        }
    }

    #[test]
    fn virtual_clock_is_unchanged_by_the_anchored_form() {
        for hz in [24u32, 60, 75, 120, 144, 240] {
            let c = VBlankClock::new(hz);
            assert_eq!(c.hz(), hz);
            for n in [0u64, 1, 7, 1000, 1 << 33] {
                let t = (n as u128 * 1_000_000_000).div_ceil(hz as u128) as u64;
                assert_eq!(c.time_of(n), t, "{hz} Hz vblank {n}");
                assert_eq!(c.count_at(t), n);
                assert_eq!(c.count_at(t + 1), n);
            }
        }
        assert_eq!(VBlankClock::new(60).period_fp() >> 16, 16_666_666);
        assert_eq!(VBlankClock::new(0).hz(), 1);
    }

    #[test]
    fn locked_clock_round_trips_on_both_sides_of_its_anchor() {
        let p = VBlank::period_fp_from_secs(1001, 60000).unwrap(); // 59.94 Hz
        let c = VBlankClock::locked(p, 17_000_000_123, 500);
        assert_eq!(c.hz(), 60);
        assert_eq!(c.time_of(500), 17_000_000_123);
        assert_eq!(c.count_at(17_000_000_123), 500);
        assert_eq!(c.count_at(17_000_000_122), 499);
        for n in [0u64, 1, 250, 499, 500, 501, 10_000, 1 << 30] {
            let t = c.time_of(n);
            assert_eq!(c.count_at(t), n, "vblank {n}");
            if t > 0 {
                assert_eq!(
                    c.count_at(t - 1),
                    n.saturating_sub(1),
                    "just before vblank {n}"
                );
            }
        }
        // counts never go backwards as time goes on
        let mut last = 0;
        for t in (0..20_000_000_000u64).step_by(3_333_331) {
            let k = c.count_at(t);
            assert!(k >= last);
            last = k;
        }
        // the period is the snapshot's: under 5 ns off after an hour of vblanks
        let hour = c.time_of(500 + 215_784) - c.time_of(500);
        let exact = 215_784u64 * 1001 * 1_000_000_000 / 60_000;
        assert!(hour.abs_diff(exact) < 5, "{hour} vs {exact}");
    }

    #[test]
    fn without_a_writer_the_phase_lock_is_the_virtual_clock() {
        let v = VBlankClock::new(60);
        let l = PhaseLock::new(v);
        assert!(!l.is_real());
        assert_eq!(l.clock(), v);
    }

    #[test]
    fn first_snapshot_locks_the_phase_without_moving_the_count_back() {
        let v = VBlankClock::new(60);
        let mut l = PhaseLock::new(v);
        // the real display's vblanks are 5 ms after the virtual ones
        let now = 10_000_000_000;
        let real = v.time_of(v.count_at(now)) + 5_000_000;
        let real = if real > now { real - 16_666_667 } else { real };
        assert_eq!(
            l.observe(snap(60, real), now),
            Observed::Locked { first: true }
        );
        let c = l.clock();
        assert!(l.is_real());
        assert!(c.count_at(now) >= v.count_at(now));
        // every later vblank is on the real grid
        let k = c.count_at(real);
        assert_eq!(c.time_of(k), real);
        for i in 1..100u64 {
            let t = c.time_of(k + i);
            let exact = real as u128 + (i as u128 * 1_000_000_000) / 60;
            assert!(
                (t as u128).abs_diff(exact) <= 1,
                "vblank +{i}: {t} vs {exact}"
            );
        }
        // WaitForVBlank waits for the real next vblank
        assert_eq!(c.next_after(real + 1), c.time_of(k + 1));
    }

    #[test]
    fn jitter_is_ignored_and_drift_relocks() {
        let mut l = PhaseLock::new(VBlankClock::new(60));
        let t0 = 1_000_000_000;
        assert!(matches!(
            l.observe(snap(60, t0), t0),
            Observed::Locked { .. }
        ));
        let c = l.clock();
        // display-link jitter: 30 us either side of the grid keeps the clock
        let t = c.time_of(c.count_at(t0) + 60);
        assert_eq!(l.observe(snap(60, t + 30_000), t + 30_000), Observed::Kept);
        assert_eq!(l.observe(snap(60, t - 30_000), t), Observed::Kept);
        assert_eq!(l.clock(), c);
        // a 0.3 ms drift relocks, keeping the count
        let k = c.count_at(t);
        assert_eq!(
            l.observe(snap(60, t + 300_000), t + 300_000),
            Observed::Locked { first: false }
        );
        assert_eq!(l.clock().count_at(t + 300_000), k);
        assert_eq!(l.clock().time_of(k), t + 300_000);
        // and the opposite way, just before a vblank of the old grid
        let c = l.clock();
        let t = c.time_of(k + 30);
        assert_eq!(
            l.observe(snap(60, t - 300_000), t - 200_000),
            Observed::Locked { first: false }
        );
        assert_eq!(l.clock().time_of(k + 30), t - 300_000);
        assert!(l.clock().count_at(t - 200_000) >= c.count_at(t - 200_000));
    }

    /// ProMotion steps and a window moved to another display: the count goes on, never back.
    #[test]
    fn period_changes_keep_the_count_continuous_and_monotonic() {
        let mut l = PhaseLock::new(VBlankClock::new(60));
        let mut now = 2_000_000_000u64;
        assert!(matches!(
            l.observe(snap(60, now), now),
            Observed::Locked { .. }
        ));
        let mut last = l.clock().count_at(now);
        for (hz, frames) in [(120u32, 240u64), (60, 60), (48, 30), (144, 300), (60, 10)] {
            let c = l.clock();
            // the display switches at its next vblank
            let switch = c.next_after(now);
            assert_eq!(
                l.observe(snap(hz, switch), switch + 1_000),
                Observed::Locked { first: false }
            );
            let n = l.clock();
            assert_eq!(n.hz(), hz);
            assert!(
                n.count_at(switch) >= c.count_at(switch),
                "{hz} Hz: back at the switch"
            );
            assert!(n.count_at(switch).abs_diff(c.count_at(switch)) <= 1);
            now = switch;
            for _ in 0..frames {
                let next = n.next_after(now);
                assert_eq!(
                    n.count_at(next),
                    n.count_at(now) + 1,
                    "{hz} Hz: one vblank per period"
                );
                assert!(n.count_at(next) > last);
                last = n.count_at(next);
                now = next;
            }
        }
    }

    #[test]
    fn stale_and_impossible_snapshots() {
        let mut l = PhaseLock::new(VBlankClock::new(60));
        let now = 100_000_000_000u64;
        // impossible periods: no display
        let mut bad = snap(60, now);
        bad.period_fp = 0;
        assert_eq!(l.observe(bad, now), Observed::Rejected(Reject::Period));
        bad.period_fp = (1_000_000u64 << 16) * 1000; // 1 Hz
        assert_eq!(l.observe(bad, now), Observed::Rejected(Reject::Period));
        assert_eq!(
            l.observe(snap(1000, now), now),
            Observed::Rejected(Reject::Period)
        );
        // another clock domain: far future or ancient
        assert_eq!(
            l.observe(snap(60, now + 40_000_000), now),
            Observed::Rejected(Reject::Future)
        );
        assert_eq!(
            l.observe(snap(60, now - 61_000_000_000), now),
            Observed::Rejected(Reject::Past)
        );
        assert!(!l.is_real());
        assert_eq!(l.clock(), VBlankClock::new(60));
        // the latest vblank may be a little ahead (the host stamped it a moment later)
        assert!(matches!(
            l.observe(snap(60, now + 1_000_000), now),
            Observed::Locked { first: true }
        ));
        // the link stopped (idle): an old snapshot never re-anchors a real clock
        let c = l.clock();
        let later = now + 30_000_000_000;
        assert_eq!(
            l.observe(snap(60, now + 1_000_000 + 2_345_678), later),
            Observed::Kept
        );
        assert_eq!(l.clock(), c);
        // ...but a first lock takes any snapshot younger than the broken-mapping bound, and an
        // old one at another rate does not jump the count (at most one vblank ahead)
        let mut f = PhaseLock::new(VBlankClock::new(60));
        let before = f.clock().count_at(now);
        assert!(matches!(
            f.observe(snap(120, now - 30_000_000_000), now),
            Observed::Locked { first: true }
        ));
        let after = f.clock().count_at(now);
        assert!(
            after >= before && after <= before + 1,
            "{before} -> {after}"
        );
        assert_eq!(f.clock().hz(), 120);
    }

    #[test]
    fn a_pacer_keeps_its_queue_across_a_relock() {
        let v = VBlankClock::new(60);
        let mut l = PhaseLock::new(v);
        let mut p = FramePacer::new(v, 3);
        let t0 = 5 * MS;
        for i in 1..=3u32 {
            assert_eq!(
                p.present(t0, 1, true),
                Pace::Queued {
                    present: i,
                    vblank: i as u64
                }
            );
        }
        // the real grid is 4 ms later than the virtual one
        assert!(matches!(
            l.observe(snap(60, v.time_of(0) + 4 * MS), t0),
            Observed::Locked { .. }
        ));
        p.set_clock(l.clock());
        let c = l.clock();
        // the queue is full: the 4th waits for frame 1, now at the real vblank 1
        assert_eq!(p.present(t0, 1, true), Pace::WaitUntil(c.time_of(1)));
        assert_eq!(c.time_of(1), v.time_of(1) + 4 * MS);
        assert_eq!(p.queued(c.time_of(1) - 1), 3);
        assert_eq!(p.queued(c.time_of(1)), 2);
        let s = p.stats(c.time_of(2));
        assert_eq!(
            (s.present_count, s.sync_refresh_count, s.sync_time),
            (2, 2, c.time_of(2))
        );
    }
    /// Fuzz find (VS1): at the start of the clock count_at saturates to 0, so the vblank
    /// "before" a snapshot may lie after it; the phase checks must not underflow.
    #[test]
    fn snapshots_before_the_first_vblank_never_underflow() {
        let mut l = PhaseLock::new(VBlankClock::new(1));
        assert!(matches!(
            l.observe(snap(60, 10_000_000_000), 10_000_000_000),
            Observed::Locked { .. }
        ));
        let r = l.observe(snap(60, 1_000_000_000), 10_020_000_000);
        assert!(
            matches!(r, Observed::Locked { .. } | Observed::Kept),
            "{r:?}"
        );
        assert!(l.clock().count_at(10_020_000_000) >= 10);
    }

    /// The fuzz target's invariants on a seeded random walk (runs on i686 under wine32 too,
    /// where the target does not): counts never go back, vblank instants map back to counts.
    #[test]
    fn random_snapshots_keep_the_clock_consistent() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for round in 0..20u64 {
            let mut l = PhaseLock::new(VBlankClock::new(24 + (round as u32 * 11) % 217));
            let mut p = FramePacer::new(l.clock(), 3);
            let mut now = rnd() >> 20;
            let mut last = l.clock().count_at(now);
            for _ in 0..2000 {
                now = now.saturating_add(rnd() % 40_000_000);
                let r = rnd();
                match r % 5 {
                    0 | 1 => {
                        let v = if r & 0x100 == 0 {
                            VBlank {
                                period_fp: (2_000_000 + rnd() % 48_000_000) << 16,
                                last_ns: now.saturating_sub(rnd() % 300_000_000),
                                max_hz: 0,
                            }
                        } else {
                            VBlank {
                                period_fp: rnd(),
                                last_ns: rnd(),
                                max_hz: 0,
                            }
                        };
                        let _ = l.observe(v, now);
                        p.set_clock(l.clock());
                    }
                    2 => {
                        if let Pace::WaitUntil(t) =
                            p.present(now, (r >> 8) as u32 % 5, r & 0x200 != 0)
                        {
                            assert!(t > now);
                        }
                    }
                    3 => assert!(p.room_at(now) >= now),
                    _ => {
                        let _ = p.stats(now);
                    }
                }
                let c = l.clock();
                let k = c.count_at(now);
                assert!(k >= last, "round {round}: {last} -> {k}");
                last = k;
                let t = c.time_of(k);
                assert!(t <= now);
                if t > 0 {
                    assert_eq!(c.count_at(t), k);
                }
            }
        }
    }

    /// Performance mode interp limiter on a swap chain's pacer: under jit one frame is queued and the Present
    /// returns just in time for the next slot; the cap paces a 45 FPS app with sync 2; neither
    /// changes anything when off (fg_pace is None in this process: no switch set).
    #[test]
    fn fg_limiter_on_the_pacer() {
        assert!(fg_pace().is_none(), "the test process sets no switch");
        let both = fg::Fg {
            jit: true,
            cap: true,
            ..fg::Fg::default()
        };
        let mut p = FramePacer::new(VBlankClock::new(60), 3);
        let mut t = 1_000 * MS;
        let mut sync = 1;
        for _ in 0..6 {
            sync = p.fg_enter(&both, t, 1);
            t += 2 * MS;
            p.fg_exit(t, 0);
            t += 22 * MS;
        }
        assert_eq!(p.max_latency(), 1, "jit holds one frame");
        assert_eq!(sync, 2, "22 ms frames on 60 Hz are capped to 30");
        assert!(p.fg_stats().1);
        let now = t;
        let Pace::Queued { vblank, .. } = p.present(now, sync, true) else {
            panic!("room for one frame");
        };
        let due = p.clock().time_of(vblank + 2);
        let wake = p.fg_wake(&both, now, vblank, sync).expect("sleeps");
        assert!(wake > now && wake < due, "{now} {wake} {due}");
        assert!(
            due - wake >= 22 * MS,
            "the measured work fits before the slot"
        );
        let off = fg::Fg::default();
        assert_eq!(p.fg_wake(&off, now, vblank, sync), None);
    }

    /// Simulates Qt's refresh loop (`QDxgiVSyncThread::run`) and returns signal times within
    /// `duration` ns of `start`.
    fn qt_loop(
        mut clock: impl FnMut(u64) -> VBlankClock,
        hz: u32,
        start: u64,
        duration: u64,
        mut wake: impl FnMut(VBlankClock, u64) -> u64,
    ) -> Vec<u64> {
        let end = start.saturating_add(duration);
        let sleep = u64::from(1000 / hz.max(1)) * MS + 30_000;
        let mut now = start;
        let mut signals = Vec::new();
        while now < end {
            let r = wake(clock(now), now).saturating_add(30_000);
            if r.saturating_sub(now) > MS {
                if r <= end {
                    signals.push(r);
                }
                now = r;
            } else {
                now = r.saturating_add(sleep);
            }
        }
        signals
    }

    #[test]
    fn qt_refresh_loop_always_gets_out_of_short_waits() {
        for hz in [60u32, 75, 120, 144, 165, 240] {
            let clock = VBlankClock::new(hz);
            let period = clock.time_of(1);
            let first_limit = u64::from(SHORT_WAITS + 2) * period;
            let dur = first_limit + 2_000 * MS + 2 * period;
            let max_gap = period + period / 2;
            for i in 0..400u64 {
                let start = i * period / 400;
                let mut wait = VBlankWait::new();
                let signals = qt_loop(|_| clock, hz, start, dur, |c, now| wait.wake(&c, now));
                assert!(!signals.is_empty(), "{hz} Hz start {i}: no signals");
                assert!(
                    signals[0] - start <= first_limit,
                    "{hz} Hz start {i}: first signal after {} ns (limit {first_limit})",
                    signals[0] - start
                );
                let last = signals[signals.len() - 1];
                assert!(
                    last - signals[0] >= 2_000 * MS,
                    "{hz} Hz start {i}: covered {} ns after first signal",
                    last - signals[0]
                );
                for w in signals.windows(2) {
                    assert!(
                        w[1] - w[0] < max_gap,
                        "{hz} Hz start {i}: gap {} ns (limit {max_gap})",
                        w[1] - w[0]
                    );
                }
            }
        }
    }

    #[test]
    fn qt_refresh_loop_can_stay_stuck_without_the_longer_wait() {
        for hz in [60u32, 120, 240] {
            let clock = VBlankClock::new(hz);
            let period = clock.time_of(1);
            let stuck = (0..400u64).any(|i| {
                qt_loop(
                    |_| clock,
                    hz,
                    i * period / 400,
                    10_000 * MS,
                    |c, now| c.next_after(now),
                )
                .is_empty()
            });
            assert!(
                stuck,
                "{hz} Hz: expected a start point with no signal in 10 s"
            );
        }
    }

    #[test]
    fn a_refresh_thread_that_falls_late_gets_out_again() {
        for hz in [60u32, 120] {
            let clock = VBlankClock::new(hz);
            let period = clock.time_of(1);
            let limit = u64::from(SHORT_WAITS + 2) * period;
            let max_gap = period + period / 2;
            let healthy_dur = clock.time_of(30) + 30_000;
            for push in (period - 950_000..=period - 50_000).step_by(50_000) {
                let mut wait = VBlankWait::new();
                let before = qt_loop(|_| clock, hz, 0, healthy_dur, |c, now| wait.wake(&c, now));
                assert_eq!(before.len(), 30, "{hz} Hz: healthy phase");
                let pushed = before[29] + push;
                let after = qt_loop(
                    |_| clock,
                    hz,
                    pushed,
                    limit + 500 * MS,
                    |c, now| wait.wake(&c, now),
                );
                assert!(!after.is_empty(), "{hz} Hz push {push}: no recovery");
                assert!(
                    after[0] - pushed <= limit,
                    "{hz} Hz push {push}: resumed after {} ns (limit {limit})",
                    after[0] - pushed
                );
                for w in after.windows(2) {
                    assert!(
                        w[1] - w[0] < max_gap,
                        "{hz} Hz push {push}: gap {} ns (limit {max_gap})",
                        w[1] - w[0]
                    );
                }
            }
        }
    }

    #[test]
    fn the_loop_ends_when_the_refresh_grid_moves() {
        let dur = 3_000 * MS;
        let t0 = 1_000 * MS;
        let longest = VBlankClock::new(60).time_of(1);
        let max_gap = u64::from(SHORT_WAITS + 3) * longest;
        let check = |signals: &[u64], start: u64, label: &str| {
            assert!(!signals.is_empty(), "{label}: no signals");
            assert!(
                signals[0] - start <= max_gap,
                "{label}: initial gap {} ns (limit {max_gap})",
                signals[0] - start
            );
            for w in signals.windows(2) {
                assert!(
                    w[1] - w[0] <= max_gap,
                    "{label}: gap {} ns (limit {max_gap})",
                    w[1] - w[0]
                );
            }
            let tail = start + dur - signals[signals.len() - 1];
            assert!(
                tail <= max_gap,
                "{label}: tail gap {tail} ns (limit {max_gap})"
            );
        };

        let p120 = VBlankClock::new(120).time_of(1);
        for i in 0..400u64 {
            let start = t0 + i * p120 / 400;
            let mut wait = VBlankWait::new();
            let signals = qt_loop(
                |now| {
                    let elapsed = now.saturating_sub(start);
                    let hz = if elapsed < 1_000 * MS {
                        120
                    } else if elapsed < 2_000 * MS {
                        60
                    } else {
                        90
                    };
                    let base = VBlankClock::new(hz);
                    let period = base.time_of(1);
                    let jump = (elapsed / (200 * MS)) * (period * 3 / 10) % period;
                    VBlankClock::locked(base.period_fp(), jump, 0)
                },
                120,
                start,
                dur,
                |c, now| wait.wake(&c, now),
            );
            check(&signals, start, "rate+phase");
        }

        let base60 = VBlankClock::new(60);
        for i in 0..400u64 {
            let start = t0 + i * longest / 400;
            let mut wait = VBlankWait::new();
            let signals = qt_loop(
                |now| {
                    let elapsed = now.saturating_sub(start);
                    let jump = (elapsed / (200 * MS)) * (longest * 3 / 10) % longest;
                    VBlankClock::locked(base60.period_fp(), jump, 0)
                },
                60,
                start,
                dur,
                |c, now| wait.wake(&c, now),
            );
            check(&signals, start, "phase-60");
        }
    }

    /// At 120 Hz the grid moves once, by every tenth of a refresh, after each possible number
    /// of short waits.
    #[test]
    fn the_loop_ends_when_the_grid_moves_during_short_waits() {
        let base = VBlankClock::new(120);
        let period = base.time_of(1);
        let limit = u64::from(2 * SHORT_WAITS + 3) * period;
        let start = period - 500_000;
        for waits in 1..=SHORT_WAITS {
            for tenth in 1..10 {
                let mut calls = 0;
                let clock = |_| {
                    calls += 1;
                    let by = if calls > waits {
                        period * tenth / 10
                    } else {
                        0
                    };
                    VBlankClock::locked(base.period_fp(), by, 0)
                };
                let mut wait = VBlankWait::new();
                let signals = qt_loop(clock, 120, start, 1_000 * MS, |c, now| wait.wake(&c, now));
                assert!(
                    signals.first().is_some_and(|s| s - start <= limit),
                    "{waits} short waits, moved by {tenth}/10: {:?}",
                    signals.first()
                );
                assert!(signals.len() >= 100, "{waits} {tenth}: {}", signals.len());
            }
        }
    }

    /// Qt's loop on one thread while another, in step with it, only makes long waits.
    #[test]
    fn another_threads_long_waits_do_not_hide_short_ones() {
        let clock = VBlankClock::new(60);
        let period = clock.time_of(1);
        let step = std::sync::Barrier::new(2);
        let rounds = SHORT_WAITS + 1;
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in 0..rounds {
                    step.wait();
                    let now = u64::from(n) * period;
                    assert_eq!(thread_wake(&clock, now), clock.next_after(now));
                    step.wait();
                }
            });
            for n in 0..rounds {
                step.wait();
                step.wait();
                let now = u64::from(n + 1) * period - 500_000;
                let long = thread_wake(&clock, now) - now >= MIN_WAIT_NS;
                assert_eq!(long, n == SHORT_WAITS, "wait {n}");
            }
        });
    }

    #[test]
    fn no_wait_ends_long_after_its_refresh() {
        for hz in [60u32, 120, 240] {
            let clock = VBlankClock::new(hz);
            let period = clock.time_of(1);
            let short_now = period - 100_000;
            let v = clock.time_of(2);
            let edges = [
                v - MIN_WAIT_NS - 1,
                v - MIN_WAIT_NS,
                v - MIN_WAIT_NS + 1,
                v - 1,
                v,
                v + 1,
            ];
            for now in (0..4 * period).step_by(97_331).chain(edges) {
                let next = clock.next_after(now);
                for count in 0..=SHORT_WAITS {
                    let mut wait = VBlankWait::new();
                    for _ in 0..count {
                        let _ = wait.wake(&clock, short_now);
                    }
                    let t = wait.wake(&clock, now);
                    assert!(
                        t > now && t >= next && t <= next + MIN_WAIT_NS,
                        "{hz} Hz now {now} count {count}: wake {t} vs next {next}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_program_that_uses_most_of_a_refresh_keeps_its_rate() {
        let dur = 10_000 * MS;
        let frames_in_10s = |hz: u32, pct: u64| -> u64 {
            let clock = VBlankClock::new(hz);
            let work = clock.time_of(1) * pct / 100;
            let mut wait = VBlankWait::new();
            let mut now = 0u64;
            let mut frames = 0u64;
            while now < dur {
                now = wait.wake(&clock, now + work) + 20_000;
                frames += 1;
            }
            frames
        };
        assert_eq!(frames_in_10s(60, 90), 600);
        assert_eq!(frames_in_10s(120, 90), 1200);
        for (hz, pct) in [(60u32, 92u64), (60, 94), (60, 95), (60, 96), (120, 92)] {
            let refreshes = u64::from(hz) * 10;
            let frames = frames_in_10s(hz, pct);
            assert!(
                frames * 1000 >= refreshes * 995,
                "{hz} Hz at {pct}% work: {frames} / {refreshes} frames"
            );
        }
        let refreshes = 600u64;
        for pct in 97..=99u64 {
            let frames = frames_in_10s(60, pct);
            assert!(
                frames * 100 >= refreshes * 88,
                "60 Hz at {pct}% work: {frames} / {refreshes} frames"
            );
        }
    }
}
