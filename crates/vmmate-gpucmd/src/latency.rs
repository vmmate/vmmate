//! LQ1 frame latency (docs/designs/frame-latency.md): how many zero-copy Presents the
//! executor may have encoded and not yet published before the next one waits (vmmate-gpu's
//! presenter), and what each depth costs in latency. Here because both sides read the switch
//! (vmmate-d3d's waitable swap chains, vmmate-gpu's presenter) and this crate builds and
//! tests on every host.
//!
//! `VMMATE_FRAME_LATENCY`: `0` (or an unknown value), depth [`BASE_DEPTH`] (the kill switch);
//! unset or `1`, adaptive (the default since BET-PRESENT S1c): [`DEEP_DEPTH`] while the executor is GPU-limited and the deeper queue
//! shortens the present interval, else [`BASE_DEPTH`]; `2` or `3`, that depth (A/B arms).
//! The app's maximum frame latency still caps the effective depth: its recorder waits for
//! the fence of the Present that many frames back, so an app at latency 1 or 2 never fills a
//! third slot.
//!
//! Pure and clock-injected (every sample carries its own durations); callers read the
//! environment ([`ENV`]) and pass the value to [`Mode::parse`].

use alloc::format;
use alloc::string::{String, ToString};
use core::time::Duration;

/// The switch.
pub const ENV: &str = "VMMATE_FRAME_LATENCY";

/// Depth with the switch at `0` (and the adaptive policy's resting depth).
pub const BASE_DEPTH: u64 = 2;
/// The deeper queue: one more frame in flight.
pub const DEEP_DEPTH: u64 = 3;
/// The deepest depth any mode uses (staging buffers kept: this plus one being encoded).
pub const MAX_DEPTH: u64 = DEEP_DEPTH;

/// Presents per decision window.
const WINDOW: u32 = 30;
/// GPU-limited: on at least half of a window's Presents, at least this many earlier ones
/// were still unpublished when it was submitted (the queue was full, whatever its depth;
/// at depth 3 the app's own fence wait may be what stops it, so the executor's wait alone
/// would read as CPU-limited)...
const GPU_LIMITED_QUEUED: u64 = BASE_DEPTH;
const GPU_LIMITED_SHARE_DIV: u32 = 2;
/// ...and a probe of depth 3 starts only when the executor also waited at least this long
/// per Present on average at depth 2 (a stall the deeper queue can remove).
const PROBE_THROTTLE_NS: u64 = 1_000_000;
/// The deeper queue stays only if the mean present interval fell by at least 1/20 (5 %)
/// and at least [`GAIN_MIN_NS`]: it costs about a GPU frame of input latency.
const GAIN_DIV: u64 = 20;
const GAIN_MIN_NS: u64 = 500_000;
/// Intervals longer than this (a stall, an alt-tab) count as this long.
const MAX_INTERVAL_NS: u64 = 250_000_000;
/// Measured windows at depth 3 before a depth-2 window measures the baseline again (a scene
/// change must not keep the deeper queue alive on an old baseline).
const RECHECK_WINDOWS: u32 = 40;
/// Presents before the next probe after one that did not pay off (doubling, capped).
const BACKOFF_MIN: u64 = 600;
const BACKOFF_MAX: u64 = 9600;
/// Presents between summary lines.
pub const SUMMARY_EVERY: u64 = 600;

/// The switch's mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Depth [`BASE_DEPTH`] (`0`, the kill switch).
    Off,
    /// [`BASE_DEPTH`] or [`DEEP_DEPTH`] by the policy (the default).
    Adaptive,
    /// Always this depth.
    Fixed(u64),
}

impl Mode {
    /// The mode for a [`ENV`] value: unset is adaptive, anything unknown off.
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            None | Some("1") => Mode::Adaptive,
            Some("2") => Mode::Fixed(BASE_DEPTH),
            Some("3") => Mode::Fixed(DEEP_DEPTH),
            _ => Mode::Off,
        }
    }
}

/// One Present as the executor saw it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    /// Since the previous Present's submission (0 for the first).
    pub interval: Duration,
    /// How long the executor waited for room after submitting it.
    pub throttle: Duration,
    /// Earlier Presents still unpublished when it was submitted.
    pub queued: u64,
}

/// Running sums of one window or one summary period.
#[derive(Clone, Copy, Debug, Default)]
struct Sums {
    n: u32,
    full: u32,
    throttle_ns: u64,
    /// Non-zero intervals (the first Present has none) and their clamped sum.
    intervals: u32,
    interval_ns: u64,
}

impl Sums {
    fn add(&mut self, s: Sample) {
        let ns = |d: Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        let t = ns(s.throttle);
        self.n = self.n.saturating_add(1);
        self.full = self
            .full
            .saturating_add(u32::from(s.queued >= GPU_LIMITED_QUEUED));
        self.throttle_ns = self.throttle_ns.saturating_add(t);
        let i = ns(s.interval).min(MAX_INTERVAL_NS);
        if i > 0 {
            self.intervals = self.intervals.saturating_add(1);
            self.interval_ns = self.interval_ns.saturating_add(i);
        }
    }
    fn mean_throttle_ns(&self) -> u64 {
        self.throttle_ns / u64::from(self.n.max(1))
    }
    fn mean_interval_ns(&self) -> u64 {
        self.interval_ns / u64::from(self.intervals.max(1))
    }
    fn gpu_limited(&self) -> bool {
        self.n > 0 && self.full.saturating_mul(GPU_LIMITED_SHARE_DIV) >= self.n
    }
}

/// Submit-to-publish time of Presents by the depth they were submitted at (the input
/// latency the queue adds: a frame waits that long between the executor and the screen).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Latency {
    /// Index 0: [`BASE_DEPTH`] and below; 1: deeper.
    pub n: [u64; 2],
    pub ns: [u64; 2],
}

impl Latency {
    /// A Present submitted at `depth` published `took` after its submission.
    pub fn add(&mut self, depth: u64, took: Duration) {
        let i = usize::from(depth > BASE_DEPTH);
        self.n[i] = self.n[i].saturating_add(1);
        self.ns[i] = self.ns[i].saturating_add(u64::try_from(took.as_nanos()).unwrap_or(u64::MAX));
    }
    /// Mean milliseconds at index `i` (None: no Present).
    fn mean_ms(&self, i: usize) -> Option<f64> {
        (self.n[i] > 0).then(|| self.ns[i] as f64 / self.n[i] as f64 / 1e6)
    }
}

/// Where the adaptive policy is. A window right after a depth change is not measured: the
/// extra frame entering (or leaving) the queue shortens (or lengthens) that window's mean
/// interval by about 1/[`WINDOW`] once, which would otherwise read as a gain (or a loss).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Depth 2, measured; `first`: the mean interval of a first window that qualified for a
    /// probe (the baseline is taken over two in a row).
    Base { first: Option<u64> },
    /// Depth 2 after depth 3: not measured.
    BaseWarm,
    /// Depth 3 just started from a depth-2 baseline `base`: not measured.
    DeepWarm { base: u64 },
    /// Depth 3, measured against `base`; `held` measured windows so far, `misses` of them
    /// in a row that did not pay.
    Deep { base: u64, held: u32, misses: u32 },
}

/// Windows in a row at depth 3 that do not pay before the policy drops to depth 2.
const DROP_MISSES: u32 = 2;

/// Whether a mean interval of `now` at depth 3 pays for the frame of latency against `base`.
fn pays(base: u64, now: u64) -> bool {
    let gain = base.saturating_sub(now);
    gain > 0 && gain >= (base / GAIN_DIV).max(GAIN_MIN_NS)
}

/// Whether a Present must wait for room: `done` published of `issued` (this one included),
/// at most `depth` may be outstanding (vmmate-gpu's presenter).
pub fn must_wait(done: u64, depth: u64, issued: u64) -> bool {
    done.saturating_add(depth) < issued
}

/// The executor's queue depth policy.
#[derive(Clone, Debug)]
pub struct Policy {
    mode: Mode,
    depth: u64,
    window: Sums,
    phase: Phase,
    /// Presents seen, and the first one a new probe may start at.
    presents: u64,
    probe_after: u64,
    backoff: u64,
    /// Summary period: its sums, deep Presents, GPU-limited and decided windows.
    period: Sums,
    period_deep: u64,
    period_limited: u32,
    period_windows: u32,
}

impl Policy {
    pub fn new(mode: Mode) -> Policy {
        let depth = match mode {
            Mode::Fixed(d) => d.clamp(1, MAX_DEPTH),
            Mode::Off | Mode::Adaptive => BASE_DEPTH,
        };
        Policy {
            mode,
            depth,
            window: Sums::default(),
            phase: Phase::Base { first: None },
            presents: 0,
            probe_after: 0,
            backoff: BACKOFF_MIN,
            period: Sums::default(),
            period_deep: 0,
            period_limited: 0,
            period_windows: 0,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Presents that may be outstanding before the next one waits.
    pub fn depth(&self) -> u64 {
        self.depth
    }

    /// Records one Present; returns the depth for the next one.
    pub fn on_present(&mut self, s: Sample) -> u64 {
        if self.mode == Mode::Off {
            return self.depth;
        }
        self.presents = self.presents.saturating_add(1);
        self.period.add(s);
        self.period_deep += u64::from(self.depth > BASE_DEPTH);
        self.window.add(s);
        if self.window.n < WINDOW {
            return self.depth;
        }
        let w = core::mem::take(&mut self.window);
        self.period_windows += 1;
        self.period_limited += u32::from(w.gpu_limited());
        if self.mode == Mode::Adaptive {
            self.decide(&w);
        }
        self.depth
    }

    fn decide(&mut self, w: &Sums) {
        let limited = w.gpu_limited();
        let now = w.mean_interval_ns();
        match self.phase {
            Phase::BaseWarm => self.phase = Phase::Base { first: None },
            Phase::Base { first } => {
                let qualifies = limited
                    && w.mean_throttle_ns() >= PROBE_THROTTLE_NS
                    && self.presents >= self.probe_after;
                self.phase = match (qualifies, first) {
                    (false, _) => Phase::Base { first: None },
                    (true, None) => Phase::Base { first: Some(now) },
                    (true, Some(f)) => {
                        self.depth = DEEP_DEPTH;
                        Phase::DeepWarm {
                            base: f / 2 + now / 2,
                        }
                    }
                };
            }
            Phase::DeepWarm { base } => {
                self.phase = Phase::Deep {
                    base,
                    held: 0,
                    misses: 0,
                }
            }
            // Decided on the interval alone: depth 3 may win so well that the queue drains
            // (no longer GPU-limited); leaving on that would oscillate.
            Phase::Deep { base, held, misses } => {
                let misses = if pays(base, now) {
                    // keeps paying: later probes start from the shortest back-off
                    self.backoff = BACKOFF_MIN;
                    0
                } else {
                    misses + 1
                };
                if misses >= DROP_MISSES {
                    self.back_to_base();
                    self.probe_after = self.presents.saturating_add(self.backoff);
                    self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
                } else if held + 1 >= RECHECK_WINDOWS {
                    self.back_to_base();
                } else {
                    self.phase = Phase::Deep {
                        base,
                        held: held + 1,
                        misses,
                    };
                }
            }
        }
    }

    fn back_to_base(&mut self) {
        self.depth = BASE_DEPTH;
        self.phase = Phase::BaseWarm;
    }

    /// Whether [`Self::summary`] has a line now.
    pub fn summary_due(&self) -> bool {
        self.mode != Mode::Off && u64::from(self.period.n) >= SUMMARY_EVERY
    }

    /// The summary line of the period that ends at this Present (every [`SUMMARY_EVERY`]
    /// Presents with the switch on; None otherwise), and starts the next period.
    pub fn summary(&mut self, lat: &Latency) -> Option<String> {
        if !self.summary_due() {
            return None;
        }
        let p = core::mem::take(&mut self.period);
        let deep = core::mem::take(&mut self.period_deep);
        let (limited, windows) = (
            core::mem::take(&mut self.period_limited),
            core::mem::take(&mut self.period_windows),
        );
        let ms = |v: Option<f64>| v.map_or_else(|| "-".to_string(), |m| format!("{m:.2}"));
        Some(format!(
            "frame latency {:?}: depth {} now; depth {} on {:.0}% of {} presents; gpu-limited windows {limited}/{windows}; present interval {:.2}ms; throttle {:.2}ms/present; submit->shown {}ms at depth <= {BASE_DEPTH}, {}ms at depth {DEEP_DEPTH} (n {} / {})",
            self.mode,
            self.depth,
            DEEP_DEPTH,
            deep as f64 * 100.0 / f64::from(p.n),
            p.n,
            p.mean_interval_ns() as f64 / 1e6,
            p.mean_throttle_ns() as f64 / 1e6,
            ms(lat.mean_ms(0)),
            ms(lat.mean_ms(1)),
            lat.n[0],
            lat.n[1],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: f64) -> Duration {
        Duration::from_secs_f64(v / 1e3)
    }

    /// `n` Presents of one shape; a Present that waited found the queue full.
    fn feed(p: &mut Policy, n: u32, interval_ms: f64, throttle_ms: f64) -> u64 {
        let queued = if throttle_ms > 0.0 { p.depth() } else { 0 };
        feed_q(p, n, interval_ms, throttle_ms, queued)
    }

    fn feed_q(p: &mut Policy, n: u32, interval_ms: f64, throttle_ms: f64, queued: u64) -> u64 {
        let mut d = p.depth();
        for _ in 0..n {
            d = p.on_present(Sample {
                interval: ms(interval_ms),
                throttle: ms(throttle_ms),
                queued,
            });
        }
        d
    }

    #[test]
    fn the_switch_parses_digits_only() {
        assert_eq!(Mode::parse(None), Mode::Adaptive);
        assert_eq!(Mode::parse(Some("0")), Mode::Off);
        assert_eq!(Mode::parse(Some("1")), Mode::Adaptive);
        assert_eq!(Mode::parse(Some(" 1 ")), Mode::Adaptive);
        assert_eq!(Mode::parse(Some("2")), Mode::Fixed(2));
        assert_eq!(Mode::parse(Some("3")), Mode::Fixed(3));
        assert_eq!(Mode::parse(Some("4")), Mode::Off);
        assert_eq!(Mode::parse(Some("adaptive")), Mode::Off);
        assert_eq!(Mode::parse(Some("")), Mode::Off);
    }

    #[test]
    fn off_and_fixed_never_move() {
        let mut off = Policy::new(Mode::Off);
        assert_eq!(feed(&mut off, 300, 20.0, 8.0), BASE_DEPTH);
        assert!(off.summary(&Latency::default()).is_none());
        let mut three = Policy::new(Mode::Fixed(3));
        assert_eq!(three.depth(), 3);
        assert_eq!(feed(&mut three, 300, 20.0, 0.0), 3);
        let mut two = Policy::new(Mode::Fixed(2));
        assert_eq!(feed(&mut two, 300, 20.0, 8.0), 2);
    }

    #[test]
    fn a_cpu_limited_executor_stays_at_two() {
        let mut p = Policy::new(Mode::Adaptive);
        // nothing queued: the GPU keeps up
        assert_eq!(feed_q(&mut p, 300, 16.7, 0.0, 0), BASE_DEPTH);
        assert_eq!(feed_q(&mut p, 300, 16.7, 0.0, 1), BASE_DEPTH);
        // full queue and long waits, but on fewer than half the Presents
        for _ in 0..10 {
            feed(&mut p, 2, 16.7, 0.0);
            feed(&mut p, 1, 16.7, 9.0);
        }
        assert_eq!(p.depth(), BASE_DEPTH);
        // full queue on every Present, but waits under 1 ms on average: nothing to remove
        assert_eq!(feed(&mut p, 60, 16.7, 0.5), BASE_DEPTH);
    }

    /// Two GPU-limited windows at depth 2 (the baseline) start a probe.
    fn probe(p: &mut Policy, interval_ms: f64) {
        assert_eq!(
            feed(p, WINDOW, interval_ms, 5.0),
            BASE_DEPTH,
            "first baseline window"
        );
        assert_eq!(
            feed(p, WINDOW, interval_ms, 5.0),
            DEEP_DEPTH,
            "probe after two"
        );
    }

    #[test]
    fn a_gpu_limited_window_probes_three_and_keeps_it_when_it_pays() {
        let mut p = Policy::new(Mode::Adaptive);
        assert_eq!(feed(&mut p, WINDOW * 2 - 1, 20.0, 5.0), BASE_DEPTH);
        assert_eq!(
            feed(&mut p, 1, 20.0, 5.0),
            DEEP_DEPTH,
            "decided at the window's end"
        );
        // 10 % shorter frames at depth 3 (after the unmeasured warm-up window): kept
        assert_eq!(feed(&mut p, WINDOW * 5, 18.0, 4.0), DEEP_DEPTH);
        // at depth 3 the app's fence wait stops it first: the executor no longer waits
        assert_eq!(feed_q(&mut p, WINDOW * 5, 18.0, 0.0, 2), DEEP_DEPTH);
    }

    #[test]
    fn depth_three_winning_so_well_that_the_queue_drains_stays() {
        let mut p = Policy::new(Mode::Adaptive);
        probe(&mut p, 20.0);
        // the GPU bubble is gone: shorter frames, nothing queued, no waits (CPU-bound now)
        assert_eq!(feed_q(&mut p, WINDOW * 10, 16.0, 0.0, 0), DEEP_DEPTH);
    }

    #[test]
    fn the_one_off_gain_of_the_extra_frame_entering_is_not_a_gain() {
        let mut p = Policy::new(Mode::Adaptive);
        probe(&mut p, 20.0);
        // the warm-up window: one frame fewer waits, about 1/WINDOW shorter, not measured
        assert_eq!(feed(&mut p, WINDOW, 19.33, 5.0), DEEP_DEPTH);
        // then no real gain, two windows in a row: back to 2
        assert_eq!(feed(&mut p, WINDOW, 20.0, 5.0), DEEP_DEPTH);
        assert_eq!(feed(&mut p, WINDOW, 20.0, 5.0), BASE_DEPTH);
        // 3 % is under the 5 % bar as well
        let mut p = Policy::new(Mode::Adaptive);
        probe(&mut p, 20.0);
        feed(&mut p, WINDOW, 20.0, 5.0);
        assert_eq!(feed(&mut p, WINDOW * 2, 19.4, 5.0), BASE_DEPTH);
        // and 5 % of a short frame is under the 0.5 ms floor
        let mut p = Policy::new(Mode::Adaptive);
        feed(&mut p, WINDOW * 2, 4.0, 2.0);
        assert_eq!(p.depth(), DEEP_DEPTH);
        feed(&mut p, WINDOW, 4.0, 2.0);
        assert_eq!(feed(&mut p, WINDOW * 2, 3.7, 2.0), BASE_DEPTH);
    }

    #[test]
    fn one_noisy_window_neither_starts_nor_ends_a_probe() {
        let mut p = Policy::new(Mode::Adaptive);
        // a single GPU-limited window between CPU-limited ones: no probe
        for _ in 0..5 {
            assert_eq!(feed(&mut p, WINDOW, 20.0, 5.0), BASE_DEPTH);
            assert_eq!(feed_q(&mut p, WINDOW, 20.0, 0.0, 0), BASE_DEPTH);
        }
        probe(&mut p, 20.0);
        feed(&mut p, WINDOW, 18.0, 4.0);
        assert_eq!(feed(&mut p, WINDOW, 18.0, 4.0), DEEP_DEPTH, "pays");
        assert_eq!(feed(&mut p, WINDOW, 20.0, 5.0), DEEP_DEPTH, "one miss");
        assert_eq!(feed(&mut p, WINDOW, 18.0, 4.0), DEEP_DEPTH, "pays again");
        assert_eq!(
            feed(&mut p, WINDOW, 20.0, 5.0),
            DEEP_DEPTH,
            "a miss, not two in a row"
        );
    }

    #[test]
    fn the_baseline_is_the_mean_of_two_windows() {
        let mut p = Policy::new(Mode::Adaptive);
        feed(&mut p, WINDOW, 22.0, 5.0);
        feed(&mut p, WINDOW, 18.0, 5.0);
        assert_eq!(p.phase, Phase::DeepWarm { base: 20_000_000 });
    }

    #[test]
    fn a_probe_without_gain_backs_off_doubling_up_to_the_cap() {
        let mut p = Policy::new(Mode::Adaptive);
        let fail = |p: &mut Policy| {
            assert_eq!(feed(p, WINDOW, 20.0, 5.0), DEEP_DEPTH, "warm-up");
            assert_eq!(feed(p, WINDOW, 19.8, 5.0), DEEP_DEPTH, "1 %: a miss");
            assert_eq!(
                feed(p, WINDOW, 19.8, 5.0),
                BASE_DEPTH,
                "two: not worth a frame"
            );
        };
        probe(&mut p, 20.0);
        fail(&mut p);
        // no new probe for BACKOFF_MIN Presents, then one (its two baseline windows after)
        let windows = |b: u64| u32::try_from(b).unwrap() / WINDOW;
        for _ in 0..windows(BACKOFF_MIN) {
            assert_eq!(feed(&mut p, WINDOW, 20.0, 5.0), BASE_DEPTH);
        }
        assert_eq!(feed(&mut p, WINDOW, 20.0, 5.0), DEEP_DEPTH);
        fail(&mut p);
        // twice as long now
        for _ in 0..windows(2 * BACKOFF_MIN) {
            assert_eq!(feed(&mut p, WINDOW, 20.0, 5.0), BASE_DEPTH);
        }
        assert_eq!(feed(&mut p, WINDOW, 20.0, 5.0), DEEP_DEPTH);
        // the back-off never exceeds its cap
        for _ in 0..2000 {
            feed(&mut p, WINDOW, 20.0, 5.0);
        }
        assert_eq!(p.backoff, BACKOFF_MAX);
        assert!(p.probe_after <= p.presents + BACKOFF_MAX);
    }

    #[test]
    fn depth_three_is_rechecked_against_a_fresh_baseline() {
        let mut p = Policy::new(Mode::Adaptive);
        probe(&mut p, 20.0);
        feed(&mut p, WINDOW, 18.0, 4.0);
        for _ in 0..RECHECK_WINDOWS - 1 {
            assert_eq!(feed(&mut p, WINDOW, 18.0, 4.0), DEEP_DEPTH);
        }
        // the scene changed meanwhile: depth 2 measures again
        assert_eq!(feed(&mut p, WINDOW, 18.0, 4.0), BASE_DEPTH);
        assert_eq!(feed(&mut p, WINDOW, 15.0, 0.0), BASE_DEPTH, "warm-up");
        // no wait at depth 2 any more: nothing for depth 3 to remove
        assert_eq!(feed_q(&mut p, WINDOW * 4, 15.0, 0.0, 2), BASE_DEPTH);
        // waits again: probes again
        probe(&mut p, 15.0);
    }

    #[test]
    fn stalls_and_the_first_present_do_not_skew_the_interval() {
        let mut s = Sums::default();
        s.add(Sample::default());
        s.add(Sample {
            interval: ms(20.0),
            ..Sample::default()
        });
        assert_eq!(
            s.mean_interval_ns(),
            20_000_000,
            "the first Present has no interval"
        );
        s.add(Sample {
            interval: Duration::from_secs(30),
            ..Sample::default()
        });
        assert_eq!(s.mean_interval_ns(), (20_000_000 + MAX_INTERVAL_NS) / 2);
    }

    #[test]
    fn room_is_the_depth_of_unpublished_presents() {
        assert!(!must_wait(0, 2, 1));
        assert!(!must_wait(0, 2, 2));
        assert!(must_wait(0, 2, 3));
        assert!(!must_wait(0, 3, 3));
        assert!(must_wait(0, 3, 4));
        assert!(!must_wait(5, 2, 7));
        assert!(!must_wait(u64::MAX, 3, u64::MAX));
    }

    #[test]
    fn extreme_samples_do_not_overflow() {
        let mut p = Policy::new(Mode::Adaptive);
        for _ in 0..WINDOW * 3 {
            p.on_present(Sample {
                interval: Duration::MAX,
                throttle: Duration::MAX,
                queued: u64::MAX,
            });
            p.on_present(Sample::default());
        }
        assert!(p.depth() == BASE_DEPTH || p.depth() == DEEP_DEPTH);
        let mut l = Latency::default();
        l.add(3, Duration::MAX);
        l.add(3, Duration::MAX);
        l.add(0, Duration::ZERO);
        assert_eq!(l.ns[1], u64::MAX);
        assert_eq!(l.n, [1, 2]);
    }

    #[test]
    fn latency_is_split_by_depth_and_summarised() {
        let mut l = Latency::default();
        l.add(1, ms(10.0));
        l.add(2, ms(30.0));
        l.add(3, ms(45.0));
        assert_eq!(l.n, [2, 1]);
        assert_eq!(l.mean_ms(0), Some(20.0));
        assert_eq!(l.mean_ms(1), Some(45.0));
        let mut p = Policy::new(Mode::Adaptive);
        feed(&mut p, u32::try_from(SUMMARY_EVERY).unwrap() - 1, 20.0, 5.0);
        assert!(p.summary(&l).is_none(), "not a full period yet");
        feed(&mut p, 1, 20.0, 5.0);
        let s = p
            .summary(&l)
            .expect("a summary every SUMMARY_EVERY presents");
        assert!(s.contains("frame latency Adaptive"), "{s}");
        assert!(s.contains("of 600 presents"), "{s}");
        assert!(s.contains("gpu-limited windows"), "{s}");
        assert!(
            s.contains("20.00ms at depth <= 2, 45.00ms at depth 3"),
            "{s}"
        );
        assert!(p.summary(&l).is_none(), "the next period starts empty");
    }
}
