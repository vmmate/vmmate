//! Lines for waits of ours long enough to surface as an app's critical-section timeout (GI1
//! FFXV with `VMMATE_D3D11_GPU_INDIRECT=1`, 12 Nov: Wine's "RtlpWaitForCriticalSection ...
//! blocked by <thread>", which Wine prints after 5 s, and no line of ours). Our waits are silent up
//! to their own limits (a fence wait 10 s, a ring-full wait while the executor makes progress,
//! the recorder lock without one), so the log could not say whether the section's owner was in
//! this DLL. Reported, for the recorder lock, a GPU fence, ring space under the lock and ring space
//! before it (the unlocked reserve, a kind of its own so the two can be told apart):
//!
//! - a wait of [`STALL`] or more, when it is at least twice the longest one already reported of
//!   its kind (so a 2 s wait while loading does not hide a 60 s one later);
//! - a fence or ring wait still going, from inside its loop, at [`STALL`] and every doubling (a
//!   wait that never ends still prints);
//! - for a recorder-lock wait, the thread that held the lock when it began and the last long wait
//!   a thread made while holding it, when that wait ended inside this one (the holder may have
//!   taken the lock again since: std's Mutex lets it barge);
//! - per kind, the count, total and longest of the waits of [`STALL`] or more ([`summary`], at
//!   the profile tick and device release).
//!
//! The device's sink (`com`'s `log_line`) adds the indirect-call counts. Host-portable and
//! self-contained: the recorder uses it, and other crates' tests compile the recorder from its
//! source.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A wait this long is reported (Wine reports a critical section after 5 s); 100 ms in tests,
/// so they run in a fraction of a second.
pub const STALL: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(2)
};

/// A wait under the recorder lock this long is kept for the lock's waiters ([`HELD`]).
const HELD_LONG: Duration = Duration::from_nanos(STALL.as_nanos() as u64 / 4);

/// What a thread waited for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The recorder lock (D3D11 device and immediate context, D3D9 device).
    Lock = 0,
    /// A GPU fence (Map, readbacks, frame latency, queries).
    Fence = 1,
    /// Space in the command ring (the executor behind).
    Ring = 2,
    /// Space in the command ring before the recorder lock is taken (`VMMATE_RING_SPACE_WAIT=1`'s
    /// reserve, `recorder::reserve_ring`): no lock held, so nobody queues behind it.
    Reserve = 3,
}

const KINDS: usize = 4;

impl Kind {
    fn name(self) -> &'static str {
        [
            "the recorder lock",
            "a GPU fence",
            "ring space",
            "ring space (unlocked reserve)",
        ][self as usize]
    }
}

/// The thread that last took the recorder lock, on a 128-byte line of its own: every lock take
/// reads it (and writes it when the holder changed).
#[repr(align(128))]
struct Hot(AtomicU32);
static HOLDER: Hot = Hot(AtomicU32::new(0));

/// Waits of [`STALL`] or more per [`Kind`]: count, total and longest (ns).
static COUNT: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static TOTAL_NS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static MAX_NS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];

/// The longest wait reported per kind (ns): process-wide, per thread in tests (they run side by
/// side).
#[cfg(not(test))]
static REPORTED_NS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
#[cfg(test)]
thread_local! {
    static REPORTED_NS: [AtomicU64; KINDS] = const { [const { AtomicU64::new(0) }; KINDS] };
    static LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A wait of [`HELD_LONG`] or more a thread made while it held the recorder lock ([`HELD`] keeps
/// the last [`HELD_KEPT`]; only such waits enter it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldWait {
    tid: u32,
    kind: Kind,
    ns: u64,
    /// When it ended ([`now_ns`]).
    end: u64,
}
static HELD: Mutex<Vec<HeldWait>> = Mutex::new(Vec::new());
const HELD_KEPT: usize = 8;

/// Where lines go (`com`'s `log_line` with the indirect-call counts once a device exists;
/// stderr before).
static SINK: OnceLock<fn(&str)> = OnceLock::new();

pub fn set_sink(sink: fn(&str)) {
    let _ = SINK.set(sink);
}

/// The calling thread's id (Wine's, as its log lines print it; a process-unique number on
/// the host).
pub fn tid() -> u32 {
    #[cfg(windows)]
    // SAFETY: argument-less query of the calling thread.
    return unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    #[cfg(not(windows))]
    {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        thread_local!(static ID: u32 = NEXT.fetch_add(1, Relaxed));
        ID.with(|i| *i)
    }
}

/// A process-wide monotonic clock (ns), comparable across threads.
fn now_ns() -> u64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// The calling thread now holds the recorder lock (every take: a load, and a store only when
/// the holder changed).
pub fn held() {
    let me = tid();
    if HOLDER.0.load(Relaxed) != me {
        HOLDER.0.store(me, Relaxed);
    }
}

/// The thread that took the recorder lock last (a waiter reads it before it blocks).
pub fn holder() -> u32 {
    HOLDER.0.load(Relaxed)
}

/// A wait of ours in progress ([`begin`]).
pub struct Wait {
    kind: Kind,
    start: Instant,
    start_ns: u64,
    /// The caller holds the recorder lock (its long waits are kept for the lock's waiters).
    under_lock: bool,
    /// When a wait still going is reported next.
    next: Duration,
}

pub fn begin(kind: Kind, under_lock: bool) -> Wait {
    Wait {
        kind,
        start: Instant::now(),
        start_ns: now_ns(),
        under_lock,
        next: STALL,
    }
}

impl Wait {
    /// In a wait loop: a wait still going is reported at [`STALL`] and at each doubling (when
    /// twice the longest reported of its kind).
    pub fn tick(&mut self, detail: impl FnOnce() -> String) {
        let took = self.start.elapsed();
        if took < self.next {
            return;
        }
        while self.next <= took {
            self.next *= 2;
        }
        report(self.kind, took, false, detail);
    }

    /// The wait ended: counted when [`STALL`] or longer, reported when twice the longest
    /// reported of its kind, and kept for the lock's waiters when made under the lock. True when
    /// a line was printed.
    pub fn end(self, detail: impl FnOnce() -> String) -> bool {
        let took = self.start.elapsed();
        if self.under_lock && took >= HELD_LONG && tid() == holder() {
            keep_held(tid(), self.kind, took, now_ns());
        }
        ended(self.kind, took, detail)
    }

    /// A contended recorder-lock wait ended (`holder`: [`holder`] before it blocked; `n`: the
    /// process's contended waits so far).
    pub fn end_lock(self, holder: u32, n: u64) -> bool {
        let took = self.start.elapsed();
        let since = self.start_ns;
        ended(Kind::Lock, took, || {
            lock_detail(holder, since, longest_held(since), n)
        })
    }
}

fn keep_held(tid: u32, kind: Kind, took: Duration, end: u64) {
    if let Ok(mut g) = HELD.lock() {
        keep(
            &mut g,
            HeldWait {
                tid,
                kind,
                ns: took.as_nanos() as u64,
                end,
            },
        );
    }
}

/// Adds `h` to the kept waits, dropping the oldest past [`HELD_KEPT`].
fn keep(held: &mut Vec<HeldWait>, h: HeldWait) {
    if held.len() == HELD_KEPT {
        held.remove(0);
    }
    held.push(h);
}

/// The longest kept wait under the lock that ended at or after `since` (a shorter one after it
/// does not hide it).
fn longest_held(since: u64) -> Option<HeldWait> {
    longest(&HELD.lock().ok()?, since)
}

fn longest(held: &[HeldWait], since: u64) -> Option<HeldWait> {
    held.iter()
        .filter(|h| h.end >= since)
        .max_by_key(|h| h.ns)
        .copied()
}

/// A recorder-lock wait's detail: its holder, and the longest long wait under the lock that
/// ended after this wait began (`since`).
fn lock_detail(holder: u32, since: u64, held: Option<HeldWait>, n: u64) -> String {
    match held.filter(|h| h.end >= since) {
        Some(h) => format!(
            "held by thread {holder:04x}; thread {:04x} waited {:.1} s for {} while holding it, \
             ending inside this wait; contended wait {n}",
            h.tid,
            h.ns as f64 / 1e9,
            h.kind.name()
        ),
        None => format!(
            "held by thread {holder:04x}, in no wait of ours that ended inside this one; \
             contended wait {n}"
        ),
    }
}

fn ended(k: Kind, took: Duration, detail: impl FnOnce() -> String) -> bool {
    if took < STALL {
        return false;
    }
    let ns = took.as_nanos() as u64;
    COUNT[k as usize].fetch_add(1, Relaxed);
    TOTAL_NS[k as usize].fetch_add(ns, Relaxed);
    MAX_NS[k as usize].fetch_max(ns, Relaxed);
    report(k, took, true, detail)
}

/// Prints the line of a wait of [`STALL`] or more (ended or still going) when it is at least
/// twice the longest one reported of its kind.
fn report(k: Kind, took: Duration, done: bool, detail: impl FnOnce() -> String) -> bool {
    let ns = took.as_nanos() as u64;
    let first = {
        let check = |r: &[AtomicU64; KINDS]| {
            let prev = r[k as usize].load(Relaxed);
            ns >= prev.saturating_mul(2) && r[k as usize].fetch_max(ns, Relaxed) == prev
        };
        #[cfg(not(test))]
        let first = check(&REPORTED_NS);
        #[cfg(test)]
        let first = REPORTED_NS.with(check);
        first
    };
    if !first {
        return false;
    }
    let line = format!(
        "stall: thread {:04x} {} {:.1} s for {}{} ({})",
        tid(),
        if done { "waited" } else { "has waited" },
        took.as_secs_f64(),
        k.name(),
        if done { "" } else { " so far" },
        detail()
    );
    #[cfg(test)]
    LINES.with(|l| l.borrow_mut().push(line.clone()));
    match SINK.get() {
        Some(sink) => sink(&line),
        None => eprintln!("vmmate-d3d: {line}"),
    }
    true
}

/// The waits of [`STALL`] or more so far, per kind (None before the first):
/// `stalls (waits of 2.0 s or more): a GPU fence 3 total 14.2 s max 9.8 s; ...`.
pub fn summary() -> Option<String> {
    let kinds: Vec<String> = [Kind::Lock, Kind::Fence, Kind::Ring, Kind::Reserve]
        .into_iter()
        .filter_map(|k| {
            let n = COUNT[k as usize].load(Relaxed);
            (n != 0).then(|| {
                format!(
                    "{} {n} total {:.1} s max {:.1} s",
                    k.name(),
                    TOTAL_NS[k as usize].load(Relaxed) as f64 / 1e9,
                    MAX_NS[k as usize].load(Relaxed) as f64 / 1e9
                )
            })
        })
        .collect();
    (!kinds.is_empty()).then(|| {
        format!(
            "stalls (waits of {:.1} s or more): {}",
            STALL.as_secs_f64(),
            kinds.join("; ")
        )
    })
}

/// Lines reported on this thread so far (tests).
#[cfg(test)]
pub(crate) fn lines() -> Vec<String> {
    LINES.with(|l| l.borrow().clone())
}

/// Forgets this thread's lines and reported maxima (tests: one may run after another on the
/// same thread).
#[cfg(test)]
pub(crate) fn reset() {
    LINES.with(|l| l.borrow_mut().clear());
    REPORTED_NS.with(|r| r.iter().for_each(|a| a.store(0, Relaxed)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_waits_are_silent_and_a_kind_reports_again_at_twice_its_longest() {
        reset();
        let s = STALL;
        assert!(!ended(
            Kind::Fence,
            s - Duration::from_millis(1),
            String::new
        ));
        assert!(ended(Kind::Fence, s, || "fence 7, completed 5".into()));
        assert!(
            !ended(Kind::Fence, s * 3 / 2, || "fence 8".into()),
            "under twice"
        );
        assert!(
            ended(Kind::Fence, s * 2, || "fence 9".into()),
            "twice the longest"
        );
        assert!(
            ended(Kind::Ring, s, || "16 MiB ring".into()),
            "a kind of its own"
        );
        let l = lines();
        assert_eq!(l.len(), 3, "{l:?}");
        assert!(
            l[0].starts_with("stall: thread ")
                && l[0].ends_with(" waited 0.1 s for a GPU fence (fence 7, completed 5)"),
            "{}",
            l[0]
        );
        assert!(
            l[1].ends_with(" waited 0.2 s for a GPU fence (fence 9)"),
            "{}",
            l[1]
        );
        assert!(
            l[2].ends_with(" waited 0.1 s for ring space (16 MiB ring)"),
            "{}",
            l[2]
        );
        let sum = summary().expect("waits counted");
        assert!(
            sum.contains("a GPU fence ") && sum.contains("ring space "),
            "{sum}"
        );
    }

    /// A wait that has not ended prints from its loop at STALL and each doubling.
    #[test]
    fn a_wait_still_going_reports_at_each_doubling() {
        reset();
        let mut w = begin(Kind::Ring, false);
        w.start -= STALL * 22 / 10;
        w.tick(|| "back-pressure".into());
        w.tick(|| "again".into());
        w.start -= STALL * 3;
        w.tick(|| "later".into());
        let l = lines();
        assert_eq!(l.len(), 2, "{l:?}");
        assert!(
            l[0].ends_with(" has waited 0.2 s for ring space so far (back-pressure)")
                && l[1].ends_with(" has waited 0.5 s for ring space so far (later)"),
            "{l:?}"
        );
        assert!(!w.end(|| "done".into()), "not twice the longest reported");
    }

    /// The unlocked reserve's ring waits (`VMMATE_RING_SPACE_WAIT=1`) are a kind of their own:
    /// their lines and the summary tell them from ring waits under the lock, and they are never
    /// kept as a wait under the lock.
    #[test]
    fn the_unlocked_reserve_is_a_kind_of_its_own() {
        reset();
        let mut w = begin(Kind::Reserve, false);
        w.start -= STALL;
        assert!(w.end(|| "65536 bytes before the recorder lock".into()));
        assert!(
            ended(Kind::Ring, STALL, || "back-pressure".into()),
            "own maximum"
        );
        let l = lines();
        assert!(
            l[0].ends_with(
                " waited 0.1 s for ring space (unlocked reserve) (65536 bytes before the recorder lock)"
            ),
            "{}",
            l[0]
        );
        assert!(
            l[1].ends_with(" waited 0.1 s for ring space (back-pressure)"),
            "{}",
            l[1]
        );
        assert!(
            summary().is_some_and(|s| s.contains("ring space (unlocked reserve) ")),
            "{:?}",
            summary()
        );
        assert!(longest_held(0).is_none_or(|h| h.kind != Kind::Reserve));
    }

    /// The lock's waiter names the last long wait under the lock only when it ended inside its
    /// own wait.
    #[test]
    fn lock_detail_names_a_held_wait_that_ended_inside_the_wait() {
        let h = HeldWait {
            tid: 0x164,
            kind: Kind::Fence,
            ns: 2_300_000_000,
            end: 500,
        };
        assert_eq!(
            lock_detail(0x164, 400, Some(h), 1),
            "held by thread 0164; thread 0164 waited 2.3 s for a GPU fence while holding it, \
             ending inside this wait; contended wait 1"
        );
        assert!(lock_detail(0x164, 600, Some(h), 2).contains("in no wait of ours"));
        assert!(lock_detail(0x164, 0, None, 3).contains("in no wait of ours"));
    }

    /// A shorter wait under the lock after a longer one, both inside the lock wait: the longer
    /// is named; only the last [`HELD_KEPT`] are kept.
    #[test]
    fn the_longest_held_wait_inside_a_lock_wait_is_named() {
        let w = |kind, ms: u64, end| HeldWait {
            tid: 7,
            kind,
            ns: ms * 1_000_000,
            end,
        };
        let mut held = Vec::new();
        keep(&mut held, w(Kind::Ring, 2300, 110));
        keep(&mut held, w(Kind::Fence, 600, 120));
        let h = longest(&held, 100).expect("kept");
        assert_eq!((h.kind, h.ns), (Kind::Ring, 2_300_000_000));
        assert!(lock_detail(7, 100, Some(h), 1).contains("waited 2.3 s for ring space"));
        assert_eq!(longest(&held, 115).map(|h| h.kind), Some(Kind::Fence));
        for i in 0..HELD_KEPT as u64 {
            keep(&mut held, w(Kind::Fence, 500, 200 + i));
        }
        assert_eq!(held.len(), HELD_KEPT);
        assert_eq!(longest(&held, 100).map(|h| h.ns), Some(500_000_000));
    }
}
