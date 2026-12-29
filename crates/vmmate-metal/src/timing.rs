//! Kick-split timing (FC1, `VMMATE_D3D_PROFILE`): what the thread running a drain spends creating
//! Metal objects, compiling (libraries and pipelines), waiting for a build another thread runs and
//! blocked on the GPU, kept per thread so a drain reads exactly its own share
//! (docs/designs/exec-frame-cost.md). Off (the default) a counted call reads one relaxed flag and
//! takes no clock; the profile switches it on before the first drain.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

static ON: AtomicBool = AtomicBool::new(false);
static BASE: OnceLock<Instant> = OnceLock::new();

/// Switches counting on for the process (`VMMATE_D3D_PROFILE`); the first call fixes the base
/// [`secs`] counts from.
pub fn enable() {
    BASE.get_or_init(Instant::now);
    ON.store(true, Ordering::Release);
}

/// Counting is on.
#[inline(always)]
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The start of a counted call: None (no clock read) while counting is off.
#[inline(always)]
pub fn start() -> Option<Instant> {
    start_with(&ON)
}

#[inline(always)]
fn start_with(flag: &AtomicBool) -> Option<Instant> {
    if flag.load(Ordering::Relaxed) {
        Some(Instant::now())
    } else {
        None
    }
}

/// Seconds from [`enable`] to `t` (0 before it).
pub fn secs(t: Instant) -> f64 {
    BASE.get()
        .map_or(0.0, |b| t.saturating_duration_since(*b).as_secs_f64())
}

/// One thread's totals, each a count and its time in nanoseconds: Metal objects created (buffers,
/// textures), Metal compiles (libraries, render and compute pipelines), waits for a build another
/// thread runs, and blocking waits for GPU work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub create_ns: u64,
    pub creates: u64,
    pub compile_ns: u64,
    pub compiles: u64,
    pub build_wait_ns: u64,
    pub build_waits: u64,
    pub wait_ns: u64,
    pub waits: u64,
}

impl Totals {
    const ZERO: Totals = Totals {
        create_ns: 0,
        creates: 0,
        compile_ns: 0,
        compiles: 0,
        build_wait_ns: 0,
        build_waits: 0,
        wait_ns: 0,
        waits: 0,
    };

    /// What this thread added since `earlier` (a reading taken on the same thread).
    pub fn since(self, earlier: Totals) -> Totals {
        Totals {
            create_ns: self.create_ns.saturating_sub(earlier.create_ns),
            creates: self.creates.saturating_sub(earlier.creates),
            compile_ns: self.compile_ns.saturating_sub(earlier.compile_ns),
            compiles: self.compiles.saturating_sub(earlier.compiles),
            build_wait_ns: self.build_wait_ns.saturating_sub(earlier.build_wait_ns),
            build_waits: self.build_waits.saturating_sub(earlier.build_waits),
            wait_ns: self.wait_ns.saturating_sub(earlier.wait_ns),
            waits: self.waits.saturating_sub(earlier.waits),
        }
    }

    /// The sum of two readings (a profile interval's drains).
    pub fn plus(self, o: Totals) -> Totals {
        Totals {
            create_ns: self.create_ns.saturating_add(o.create_ns),
            creates: self.creates.saturating_add(o.creates),
            compile_ns: self.compile_ns.saturating_add(o.compile_ns),
            compiles: self.compiles.saturating_add(o.compiles),
            build_wait_ns: self.build_wait_ns.saturating_add(o.build_wait_ns),
            build_waits: self.build_waits.saturating_add(o.build_waits),
            wait_ns: self.wait_ns.saturating_add(o.wait_ns),
            waits: self.waits.saturating_add(o.waits),
        }
    }
}

thread_local! {
    static MINE: Cell<Totals> = const { Cell::new(Totals::ZERO) };
}

fn add(t0: Option<Instant>, f: impl FnOnce(&mut Totals, u64)) {
    let Some(t0) = t0 else {
        return;
    };
    let ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
    MINE.with(|m| {
        let mut t = m.get();
        f(&mut t, ns);
        m.set(t);
    });
}

/// A Metal object creation that began at `t0` (from [`start`]) ended.
#[inline]
pub fn created(t0: Option<Instant>) {
    add(t0, |t, ns| {
        t.create_ns = t.create_ns.saturating_add(ns);
        t.creates += 1;
    });
}

/// A Metal compile (library or pipeline) that began at `t0` ended.
#[inline]
pub fn compiled(t0: Option<Instant>) {
    add(t0, |t, ns| {
        t.compile_ns = t.compile_ns.saturating_add(ns);
        t.compiles += 1;
    });
}

/// A wait that began at `t0` for a build another thread runs ended.
#[inline]
pub fn build_waited(t0: Option<Instant>) {
    add(t0, |t, ns| {
        t.build_wait_ns = t.build_wait_ns.saturating_add(ns);
        t.build_waits += 1;
    });
}

/// A blocking wait for GPU work that began at `t0` ended.
#[inline]
pub fn waited(t0: Option<Instant>) {
    add(t0, |t, ns| {
        t.wait_ns = t.wait_ns.saturating_add(ns);
        t.waits += 1;
    });
}

/// This thread's totals so far.
pub fn totals() -> Totals {
    MINE.with(Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn counts_go_to_the_calling_thread_only() {
        enable();
        let before = totals();
        created(start());
        compiled(start());
        build_waited(start());
        let t0 = start();
        std::thread::sleep(Duration::from_millis(2));
        waited(t0);
        let d = totals().since(before);
        assert_eq!(
            (d.creates, d.compiles, d.build_waits, d.waits),
            (1, 1, 1, 1)
        );
        assert!(d.wait_ns >= 2_000_000, "{d:?}");
        let other = std::thread::spawn(totals).join().unwrap();
        assert_eq!(other, Totals::default());
    }

    #[test]
    fn no_clock_is_read_while_the_flag_is_off() {
        let flag = AtomicBool::new(false);
        assert_eq!(start_with(&flag), None);
        flag.store(true, Ordering::Relaxed);
        assert!(start_with(&flag).is_some());
    }

    #[test]
    fn nothing_is_counted_without_a_start() {
        let before = totals();
        created(None);
        compiled(None);
        build_waited(None);
        waited(None);
        assert_eq!(totals().since(before), Totals::default());
    }

    #[test]
    fn since_never_wraps_and_plus_adds() {
        let a = Totals {
            create_ns: 5,
            creates: 1,
            compile_ns: 7,
            compiles: 1,
            build_wait_ns: 3,
            build_waits: 1,
            wait_ns: 9,
            waits: 2,
        };
        assert_eq!(Totals::default().since(a), Totals::default());
        assert_eq!(a.plus(a).since(a), a);
    }
}
