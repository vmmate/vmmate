//! The display's vblank clock, published by the consumer for the producer (VS1, protocol minor
//! [`crate::vsync::MINOR_VSYNC`]; docs/designs/display-vsync.md).
//!
//! The executor's host side owns a display link (vmmate-gpu `vsync`) and copies its latest
//! vblank into the ring header ([`crate::Consumer::publish_vblank`]); the producer's pacer reads
//! it at Present ([`crate::Producer::vblank`]) and locks its vblank grid to it. Times are
//! `mach_continuous_time` nanoseconds, which is what Wine's QueryPerformanceCounter counts on
//! macOS (10 MHz: QPC x 100 is the same clock), so no calibration crosses the boundary.
//!
//! [`VBlankCell`] is a single-writer seqlock (Boehm, "Can seqlocks get along with programming
//! language memory models?", MSPC 2012): the writer makes the sequence odd, stores the fields
//! and makes it even again (Release); a reader retries while the sequence is odd or changed
//! across its reads. Every field is an atomic, so a reader racing a writer (or a hostile peer
//! in shared memory) sees stale or mixed words, never undefined behaviour, and the sequence
//! check rejects mixed snapshots. The cell has its own version word: zeros (an older
//! consumer, or none yet) read as "no vblank clock".

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// The protocol minor that adds the ring header's vblank cell (`ring::OFF_VBLANK`;
/// VS1). Nothing gates on it: the cell carries its own version word,
/// and consumers that predate it leave the bytes zero.
pub const MINOR_VSYNC: u16 = 30;

/// What `VMMATE_VSYNC` selects, read the same way by the controller, the executor's display link
/// and host pacer (vmmate-gpu, vmmate-display) and the fronts' pacer (vmmate-d3d). `Real` by
/// default since the platform-defaults block (ship-all-ON; MISMATCH-GPU row 6 D-HZ,
/// FUNDAMENTALS-FIXES G26): every pacer locks to the real display's vblanks and the controller
/// gives the environment the display's top rate. `off` (or `0`, `virtual`) is the kill switch:
/// the virtual `VMMATE_SCREEN` grid, 60 Hz without a rate, as before VS1. `observe` keeps the
/// virtual clock and measures it against the display's vblanks (M-VS1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Observe,
    Real,
}

impl Mode {
    /// The mode for a value of `VMMATE_VSYNC` (unset: [`Mode::Real`]).
    #[must_use]
    pub fn of(v: Option<&str>) -> Mode {
        match v {
            Some("off" | "0" | "virtual") => Mode::Off,
            Some("observe") => Mode::Observe,
            _ => Mode::Real,
        }
    }

    /// Pacing locks to the display's vblanks.
    #[must_use]
    pub fn real(self) -> bool {
        self == Mode::Real
    }

    /// The display link runs and its vblanks are published (`real` or `observe`).
    #[must_use]
    pub fn publishes(self) -> bool {
        self != Mode::Off
    }
}

/// Layout version of [`VBlankCell`] (0: never written).
pub const VBLANK_VERSION: u32 = 1;
/// [`VBlank::period_fp`] is in units of 2^-PERIOD_FRAC_BITS ns.
pub const PERIOD_FRAC_BITS: u32 = 16;
/// Bytes of a [`VBlankCell`] (its place in the ring header: `ring::OFF_VBLANK`).
pub const CELL_BYTES: usize = 32;
/// Reads give up after this many torn attempts (a writer that died mid-update, or a peer that
/// keeps the sequence odd): the reader then has no clock, which is today's behaviour.
const READ_TRIES: u32 = 64;

/// One vblank of the display, as the host's display link reported it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VBlank {
    /// The refresh period in 2^-16 ns (60 Hz: 16_666_666.67 ns -> 1_092_266_667).
    pub period_fp: u64,
    /// The latest vblank's instant, `mach_continuous_time` ns.
    pub last_ns: u64,
    /// The display's highest refresh rate in Hz (NSScreen.maximumFramesPerSecond, or the
    /// link's nominal rate); 0: unknown.
    pub max_hz: u32,
}

impl VBlank {
    /// [`Self::period_fp`] from a period of `num / den` seconds (CoreVideo's CVTime), or None
    /// when it is not a plausible refresh period (outside 1..=1000 ms).
    pub fn period_fp_from_secs(num: i64, den: i32) -> Option<u64> {
        if num <= 0 || den <= 0 {
            return None;
        }
        let fp = ((num as u128 * 1_000_000_000u128) << PERIOD_FRAC_BITS) / den as u128;
        let ns = fp >> PERIOD_FRAC_BITS;
        (1_000_000..=1_000_000_000)
            .contains(&ns)
            .then_some(fp as u64)
    }
    /// The vblank of this clock's grid (every period from `last_ns`, both ways) nearest to `t`;
    /// `t` itself for a zero period. Ties go to the later vblank.
    pub fn nearest(&self, t: u64) -> u64 {
        let p = self.period_fp as u128;
        if p == 0 {
            return t;
        }
        let (d, after) = if t >= self.last_ns {
            (t - self.last_ns, true)
        } else {
            (self.last_ns - t, false)
        };
        let dfp = (d as u128) << PERIOD_FRAC_BITS;
        let k = if after {
            (dfp + p / 2) / p
        } else {
            (dfp + p / 2 - 1) / p
        };
        let off = ((k * p) >> PERIOD_FRAC_BITS).min(u64::MAX as u128) as u64;
        if after {
            self.last_ns.saturating_add(off)
        } else {
            self.last_ns.saturating_sub(off)
        }
    }
    /// The refresh rate this period gives, rounded to whole Hz (0 for a zero period).
    pub fn hz(&self) -> u32 {
        if self.period_fp == 0 {
            return 0;
        }
        let num = 1_000_000_000u128 << PERIOD_FRAC_BITS;
        ((num + self.period_fp as u128 / 2) / self.period_fp as u128).min(u32::MAX as u128) as u32
    }
}

/// The seqlock both the ring header and the host's process-wide clock use. `repr(C)`, 8-aligned,
/// [`CELL_BYTES`] long: offset 0 sequence, 4 version, 8 period, 16 last vblank, 24 max Hz,
/// 28 reserved (0).
#[repr(C)]
#[derive(Default)]
pub struct VBlankCell {
    seq: AtomicU32,
    version: AtomicU32,
    period_fp: AtomicU64,
    last_ns: AtomicU64,
    max_hz: AtomicU32,
    reserved: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<VBlankCell>() == CELL_BYTES);
const _: () = assert!(core::mem::align_of::<VBlankCell>() == 8);

impl VBlankCell {
    pub const fn new() -> Self {
        Self {
            seq: AtomicU32::new(0),
            version: AtomicU32::new(0),
            period_fp: AtomicU64::new(0),
            last_ns: AtomicU64::new(0),
            max_hz: AtomicU32::new(0),
            reserved: AtomicU32::new(0),
        }
    }

    /// Publishes `v`. Single writer: callers serialize their writes to one cell.
    pub fn store(&self, v: &VBlank) {
        let s = self.seq.load(Ordering::Relaxed);
        // An odd sequence left by a writer that stopped mid-update is closed by this one.
        let open = (s | 1).wrapping_add(if s & 1 == 1 { 2 } else { 0 });
        self.seq.store(open, Ordering::Relaxed);
        fence(Ordering::Release);
        self.version.store(VBLANK_VERSION, Ordering::Relaxed);
        self.period_fp.store(v.period_fp, Ordering::Relaxed);
        self.last_ns.store(v.last_ns, Ordering::Relaxed);
        self.max_hz.store(v.max_hz, Ordering::Relaxed);
        // even and never 0 (0 reads as "never written")
        let done = match open.wrapping_add(1) {
            0 => 2,
            s => s,
        };
        self.seq.store(done, Ordering::Release);
    }

    /// The latest consistent snapshot, or None: never written, another layout version, or no
    /// consistent read within a bounded number of tries.
    pub fn load(&self) -> Option<VBlank> {
        for _ in 0..READ_TRIES {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 == 0 {
                return None;
            }
            if s1 & 1 == 1 {
                core::hint::spin_loop();
                continue;
            }
            let version = self.version.load(Ordering::Relaxed);
            let v = VBlank {
                period_fp: self.period_fp.load(Ordering::Relaxed),
                last_ns: self.last_ns.load(Ordering::Relaxed),
                max_hz: self.max_hz.load(Ordering::Relaxed),
            };
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) != s1 {
                core::hint::spin_loop();
                continue;
            }
            return (version == VBLANK_VERSION).then_some(v);
        }
        None
    }

    /// The writer's update count (even: stable); a reader can tell a fresh snapshot by it.
    pub fn sequence(&self) -> u32 {
        self.seq.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn empty_cell_has_no_clock() {
        assert_eq!(VBlankCell::new().load(), None);
        assert_eq!(VBlankCell::default().load(), None);
    }

    #[test]
    fn store_then_load_round_trips() {
        let c = VBlankCell::new();
        let v = VBlank {
            period_fp: VBlank::period_fp_from_secs(1, 60).unwrap(),
            last_ns: 123_456_789_000,
            max_hz: 60,
        };
        c.store(&v);
        assert_eq!(c.load(), Some(v));
        assert_eq!(c.sequence(), 2);
        let w = VBlank {
            last_ns: v.last_ns + 16_666_667,
            ..v
        };
        c.store(&w);
        assert_eq!(c.load(), Some(w));
        assert_eq!(c.sequence(), 4);
    }

    #[test]
    fn periods_from_core_video_times() {
        let p60 = VBlank::period_fp_from_secs(1, 60).unwrap();
        assert_eq!(p60 >> PERIOD_FRAC_BITS, 16_666_666);
        assert_eq!(
            VBlank {
                period_fp: p60,
                ..Default::default()
            }
            .hz(),
            60
        );
        // CoreVideo's usual form: 1000/60000 s, and NTSC-like 1001/60000 (59.94 Hz)
        assert_eq!(VBlank::period_fp_from_secs(1000, 60000), Some(p60));
        let ntsc = VBlank::period_fp_from_secs(1001, 60000).unwrap();
        assert_eq!(ntsc >> PERIOD_FRAC_BITS, 16_683_333);
        assert_eq!(
            VBlank {
                period_fp: ntsc,
                ..Default::default()
            }
            .hz(),
            60
        );
        let p120 = VBlank::period_fp_from_secs(1, 120).unwrap();
        assert_eq!(
            VBlank {
                period_fp: p120,
                ..Default::default()
            }
            .hz(),
            120
        );
        assert_eq!(
            VBlank::period_fp_from_secs(1, 144).map(|p| p >> 16),
            Some(6_944_444)
        );
        // implausible periods: none
        for (n, d) in [
            (0, 60),
            (-1, 60),
            (1, 0),
            (1, -60),
            (1, 2000),
            (2, 1),
            (i64::MAX, 1),
        ] {
            assert_eq!(VBlank::period_fp_from_secs(n, d), None, "{n}/{d}");
        }
        assert_eq!(VBlank::default().hz(), 0);
    }

    #[test]
    fn nearest_vblank_snaps_both_ways_with_half_a_period_of_hysteresis() {
        let p = VBlank::period_fp_from_secs(1, 60).unwrap();
        let v = VBlank {
            period_fp: p,
            last_ns: 1_000_000_000,
            max_hz: 60,
        };
        let per = 16_666_666u64;
        assert_eq!(v.nearest(v.last_ns), v.last_ns);
        // a few us of jitter either side of a vblank lands on it, never on the next one
        for k in [1u64, 2, 59, 600] {
            let at = v.last_ns + ((k as u128 * p as u128) >> 16) as u64;
            // (vblank instants are whole ns of a fractional period: a ns of slack at the midpoint)
            for j in [0u64, 1, 50, 3_000, per / 2 - 2] {
                assert_eq!(v.nearest(at + j), at, "k {k} +{j}");
                assert_eq!(v.nearest(at - j), at, "k {k} -{j}");
            }
            assert_eq!(
                v.nearest(at + per / 2 + 3),
                v.nearest(at + per),
                "past half: the next"
            );
        }
        // before the anchor too
        let before = v.last_ns - ((3 * p as u128) >> 16) as u64;
        assert_eq!(v.nearest(before + 10), before);
        assert_eq!(v.nearest(before - 10), before);
        assert_eq!(VBlank::default().nearest(42), 42);
        // no overflow at the ends of the clock
        let far = VBlank {
            period_fp: p,
            last_ns: u64::MAX - 5,
            max_hz: 60,
        };
        assert!(far.nearest(0) <= per);
        assert!(v.nearest(u64::MAX) >= u64::MAX - per);
    }

    #[test]
    fn a_writer_stopped_mid_update_is_closed_by_the_next_and_never_read() {
        let c = VBlankCell::new();
        let v = VBlank {
            period_fp: 1 << 40,
            last_ns: 7,
            max_hz: 60,
        };
        c.store(&v);
        // a writer that died after opening the sequence
        c.seq.store(3, Ordering::Relaxed);
        c.last_ns.store(999, Ordering::Relaxed);
        assert_eq!(c.load(), None);
        c.store(&v);
        assert_eq!(c.sequence() & 1, 0);
        assert_eq!(c.load(), Some(v));
    }

    #[test]
    fn a_wrapping_sequence_skips_zero() {
        let c = VBlankCell::new();
        let v = VBlank {
            period_fp: 1 << 40,
            last_ns: 9,
            max_hz: 60,
        };
        c.seq.store(u32::MAX - 1, Ordering::Relaxed);
        c.store(&v);
        assert_eq!(c.sequence(), 2);
        assert_eq!(c.load(), Some(v));
    }

    #[test]
    fn another_layout_version_is_no_clock() {
        let c = VBlankCell::new();
        c.store(&VBlank {
            period_fp: 1 << 40,
            last_ns: 1,
            max_hz: 1,
        });
        c.version.store(VBLANK_VERSION + 1, Ordering::Relaxed);
        assert_eq!(c.load(), None);
    }

    /// A reader racing the writer sees only snapshots the writer stored: the writer keeps the
    /// three fields in a fixed relation, which a torn read would break.
    #[test]
    fn concurrent_reads_are_never_torn() {
        let c = Arc::new(VBlankCell::new());
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (c, stop) = (c.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut i = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    c.store(&VBlank {
                        period_fp: i,
                        last_ns: i.wrapping_mul(3),
                        max_hz: (i as u32).wrapping_mul(5),
                    });
                    i += 1;
                }
                i
            })
        };
        let (mut seen, mut last) = (0u32, 0u64);
        let start = std::time::Instant::now();
        while seen < 20_000 && start.elapsed() < std::time::Duration::from_secs(20) {
            if let Some(v) = c.load() {
                assert_eq!(v.last_ns, v.period_fp.wrapping_mul(3), "torn: {v:?}");
                assert_eq!(
                    v.max_hz,
                    (v.period_fp as u32).wrapping_mul(5),
                    "torn: {v:?}"
                );
                assert!(v.period_fp >= last, "went backwards: {v:?} after {last}");
                last = v.period_fp;
                seen += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let wrote = writer.join().unwrap();
        assert!(seen > 0 && wrote > 1);
    }
}
