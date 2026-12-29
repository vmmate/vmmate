//! The display clock every pacer runs on (VS1, docs/designs/display-vsync.md).
//!
//! `VMMATE_VSYNC=off` (the kill switch; [`vmmate_gpucmd::vsync::Mode`]): the virtual display's
//! grid, `VMMATE_SCREEN=<w>x<h>@<hz>` (60 Hz without a rate), exactly as before VS1. Real (the
//! default since the platform-defaults block): a process-wide [`PhaseLock`] fed with the
//! executor's display-link vblanks, which every Present reads from its device's ring under the
//! recorder lock it already holds ([`note`]): no crossing is added. Until the first vblank
//! arrives (or when the executor has no display link) the clock stays virtual, whose rate the
//! controller sets from the real display under the same switch. `VMMATE_VSYNC=observe`: the
//! virtual clock as off, while the executor still publishes the display's vblanks; every
//! Present measures how far its vblank (SyncQPCTime) lies from the display's grid (also under
//! `real`), logged per 300 Presents: M-VS1's phase test, which needs no faster display.

use super::{log_line, now_ns};
use crate::vblank::{self, Observed, PhaseLock, VBlankClock};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use vmmate_gpucmd::vsync::Mode;

/// `VMMATE_VSYNC` ([`Mode::of`], read once; logged once).
fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| {
        let m = Mode::of(vmmate_brand::var("VMMATE_VSYNC").ok().as_deref());
        log_line(match m {
            Mode::Real => "vsync: real: pacing locks to the display's vblanks once the executor reports them (VMMATE_VSYNC=off: the virtual clock)",
            Mode::Observe => "vsync: VMMATE_VSYNC=observe: the virtual clock, measured against the display's vblanks",
            Mode::Off => "vsync: VMMATE_VSYNC=off: the virtual clock",
        });
        m
    })
}

/// Pacing locks to the display's vblanks (VMMATE_VSYNC real, the default).
pub(crate) fn real() -> bool {
    mode().real()
}

/// VMMATE_VSYNC real or `observe`: the executor's vblanks are read and measured against.
fn measures() -> bool {
    mode().publishes()
}

/// The skew of this Present's vblank from the display's grid, accumulated and logged per
/// [`SKEW_WINDOW`] Presents (and overall).
fn measure(v: &vmmate_gpucmd::vsync::VBlank, now: u64) {
    const SKEW_WINDOW: u64 = 300;
    static STATS: Mutex<(vblank::SkewStats, vblank::SkewStats)> =
        Mutex::new((vblank::SkewStats::new(), vblank::SkewStats::new()));
    let c = clock();
    // the vblank frame statistics report for a Present now (SyncQPCTime, 100 ns ticks)
    let sync = c.time_of(c.count_at(now)) / 100 * 100;
    let period = v.period_fp >> vmmate_gpucmd::vsync::PERIOD_FRAC_BITS;
    let k = vblank::skew_ns(sync, v.last_ns, period);
    let Ok(mut s) = STATS.lock() else {
        return;
    };
    s.0.add(k);
    s.1.add(k);
    if s.0.n == SKEW_WINDOW {
        log_line(&format!(
            "vsync: skew of SyncQPCTime from the display's vblanks ({}): last {} presents mean {:.1} us sd {:.1} us; all {} presents mean {:.1} us sd {:.1} us; period {} us",
            if real() { "real" } else { "observe" },
            s.0.n,
            s.0.mean() / 1000.0,
            s.0.sd() / 1000.0,
            s.1.n,
            s.1.mean() / 1000.0,
            s.1.sd() / 1000.0,
            period / 1000
        ));
        s.0 = vblank::SkewStats::new();
    }
}

/// The virtual display's clock (`VMMATE_SCREEN`'s rate, default 60 Hz).
fn virtual_clock() -> VBlankClock {
    static C: OnceLock<VBlankClock> = OnceLock::new();
    *C.get_or_init(|| {
        let spec = std::env::var("VMMATE_SCREEN").ok();
        VBlankClock::new(vblank::refresh_from_screen_spec(spec.as_deref()))
    })
}

fn lock() -> &'static Mutex<PhaseLock> {
    static L: OnceLock<Mutex<PhaseLock>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(PhaseLock::new(virtual_clock())))
}

/// The display's clock now.
pub(crate) fn clock() -> VBlankClock {
    if !real() {
        return virtual_clock();
    }
    lock()
        .lock()
        .map_or_else(|_| virtual_clock(), |l| l.clock())
}

/// Takes the executor's latest vblank from a device's ring, at Present (the caller holds the
/// recorder anyway). Off: nothing is read.
pub(crate) fn note(r: &crate::recorder::Recorder) {
    if !measures() {
        return;
    }
    let Some(v) = r.vblank() else {
        return;
    };
    let now = now_ns();
    measure(&v, now);
    if !real() {
        return;
    }
    let Ok(mut l) = lock().lock() else {
        return;
    };
    match l.observe(v, now) {
        Observed::Kept => {}
        Observed::Locked { first: true } => log_line(&format!(
            "vsync: locked to the display: {} Hz (period {} ns, max {} Hz), last vblank {} us ago",
            l.clock().hz(),
            v.period_fp >> vmmate_gpucmd::vsync::PERIOD_FRAC_BITS,
            v.max_hz,
            now.saturating_sub(v.last_ns) / 1000
        )),
        Observed::Locked { first: false } => {
            static N: AtomicU32 = AtomicU32::new(0);
            if N.fetch_add(1, Ordering::Relaxed) < 8 {
                log_line(&format!("vsync: relocked: {} Hz", l.clock().hz()));
            }
        }
        Observed::Rejected(why) => {
            static N: AtomicU32 = AtomicU32::new(0);
            if N.fetch_add(1, Ordering::Relaxed) == 0 {
                log_line(&format!(
                    "vsync: the executor's vblank is unusable here ({why:?}: last {} ns, now {now} ns, period {} ns); the clock stays virtual",
                    v.last_ns,
                    v.period_fp >> vmmate_gpucmd::vsync::PERIOD_FRAC_BITS
                ));
            }
        }
    }
}
