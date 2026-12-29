//! Invalidations requested where the translation lock cannot be taken: Wine's protection hook
//! (engine patch arm64/0019) reports memory another process changed here (VirtualProtectEx,
//! remote commits, frees, views), which runs as a system APC, possibly inside the SIGUSR1
//! handler of a thread that was anywhere (in malloc, or while another thread holds the lock).
//! [`push`] only stores atomics (async-signal-safe); the next run loop to see [`pending`]
//! applies the ranges under the lock ([`drain_counted`]) and then kicks every thread out of generated
//! code ([`KICK_ALL`]), since a thread looping in a block that branches to itself never passes
//! through anything invalidation unlinks.
//!
//! A ring of 64 entries: a producer claims an index, writes the range, then publishes the index
//! in the slot's sequence word. The consumer (one at a time: it holds the lock) applies the
//! published entries in order. It drops every translation instead when producers lapped it,
//! when a slot was reused while it read it, or when a claimed slot stays unpublished for
//! [`STUCK_NS`] (a producer killed between its claim and its publish would otherwise keep
//! [`pending`] true, and the lock taken on every run-loop iteration, forever).
//!
//! Why a full drop is enough: a producer pushes after the memory changed, and claims its index
//! before the drain reads [`HEAD`], for every index the drain skips (it moves the tail only to
//! the head it read first). The full drop runs after that read, so it covers every skipped
//! entry.
//!
//! A slot is written like a seqlock with one writer at a time: the producer takes it by
//! changing its sequence from an older index's to [`BUSY`] (compare-and-swap, then a release
//! fence), writes the range, then publishes its index; the drain re-reads the sequence after
//! the range and drops everything when it changed. A producer that cannot take its slot (the
//! ring lapped while it was preempted: a newer producer holds or published the slot, or
//! another one is writing it) writes nothing and asks for a full drop ([`FORCE`]). So no
//! entry is ever torn by two writers (a plain BUSY store was not enough: a writer preempted
//! between its range's two stores finished them after a newer writer's publish).
//!
//! Accepted degraded mode: a thread killed between taking its slot and publishing leaves the
//! slot BUSY for good. The drain gives the entry up after [`STUCK_NS`] as for any unpublished
//! one, but every later producer that lands on that slot (one push in 64) finds it busy and
//! asks for a full drop: still correct, only slower. (A per-slot generation would let a later
//! producer take the slot over; not done, the case needs a thread killed inside a signal
//! handler's few stores.)
//!
//! [`GIVEUP`] is bumped whenever the drain skips entries (a give-up, a lap, a slot reused
//! while read). A producer that sees the bump after publishing, or sees the ring lapped past
//! its index, asks for one more full drop ([`FORCE`]): belt and braces, since the full drop
//! that skipped it already covers its range.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};

use super::Jit;

const N: u64 = 64;
/// How long the oldest claimed slot may stay unpublished before it is given up (ns).
const STUCK_NS: u64 = 100_000_000;
static HEAD: AtomicU64 = AtomicU64::new(0);
static TAIL: AtomicU64 = AtomicU64::new(0);
/// When the drain first found the tail slot claimed but unpublished (ns since [`T0`]; 0: not).
static STUCK_SINCE: AtomicU64 = AtomicU64::new(0);
/// Bumped each time the drain skips entries (a slot given up, the ring lapped, a slot reused
/// while read).
static GIVEUP: AtomicU64 = AtomicU64::new(0);
/// A producer published after entries were skipped, or after the ring lapped its index: the
/// next drain drops everything.
static FORCE: AtomicBool = AtomicBool::new(false);
static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn now_ns() -> u64 {
    T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64 + 1
}
static SEQ: [AtomicU64; N as usize] = [const { AtomicU64::new(0) }; N as usize];
/// A slot's sequence while a producer writes it (never an index + 1).
const BUSY: u64 = u64::MAX;
static ADDR: [AtomicU64; N as usize] = [const { AtomicU64::new(0) }; N as usize];
static LEN: [AtomicU64; N as usize] = [const { AtomicU64::new(0) }; N as usize];

/// The host's "kick every thread out of generated code" (`extern "C" fn()`, registered by the
/// emulator DLL; called in normal context after a drain dropped translations).
pub static KICK_ALL: AtomicUsize = AtomicUsize::new(0);

/// Record that the translations of `[addr, addr+len)` must go (async-signal-safe).
pub fn push(addr: u64, len: u64) {
    let epoch = GIVEUP.load(Ordering::SeqCst);
    let i = HEAD.fetch_add(1, Ordering::AcqRel);
    fill(i, epoch, addr, len);
    // K5.9: counted in the PEB word after the claim (a drain that counted it read the head after
    // it), when the range may hold tracked code
    if super::smc::holds_code(addr, addr.saturating_add(len)) {
        super::codeword::queued();
    }
}

/// Write and publish entry `i` (claimed by [`push`] when the give-up epoch was `epoch`).
fn fill(i: u64, epoch: u64, addr: u64, len: u64) {
    let k = (i % N) as usize;
    // take the slot (seqlock writer, the only one): from an older index's sequence to BUSY;
    // a drain that reads any of the range below sees BUSY or a later sequence when it re-reads
    let mut cur = SEQ[k].load(Ordering::SeqCst);
    loop {
        if cur == BUSY || cur > i {
            // lapped while preempted: a newer producer holds or published this slot (or
            // another writes it); our range is covered by the full drop we ask for
            FORCE.store(true, Ordering::SeqCst);
            return;
        }
        match SEQ[k].compare_exchange_weak(cur, BUSY, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => break,
            Err(v) => cur = v,
        }
    }
    fence(Ordering::Release);
    ADDR[k].store(addr, Ordering::Release);
    LEN[k].store(len, Ordering::Release);
    SEQ[k].store(i + 1, Ordering::SeqCst);
    if GIVEUP.load(Ordering::SeqCst) != epoch || HEAD.load(Ordering::SeqCst) - i >= N {
        // the drain may have given this slot up, or the ring lapped it, while it was being
        // written
        FORCE.store(true, Ordering::Release);
    }
}

/// Are there recorded ranges not applied yet?
pub fn pending() -> bool {
    HEAD.load(Ordering::Acquire) != TAIL.load(Ordering::Acquire) || FORCE.load(Ordering::Acquire)
}

/// Apply the recorded ranges (the caller holds the translation lock). True when translations
/// were dropped (the caller then kicks the threads, [`kick_all`], after the unlock), and, when it
/// applied everything claimed before it started, K5.9's count of invalidations it covered (the
/// caller takes them off the PEB word after the kick, [`super::codeword::settled`]).
pub(crate) fn drain_counted(jit: &mut Jit) -> (bool, Option<u32>) {
    let counted = super::codeword::counted();
    let head = HEAD.load(Ordering::SeqCst);
    let dropped = drain_with(|a, n| jit.invalidate(a, n));
    // every entry claimed before `head` applied (or dropped by a full drop): the invalidations
    // counted before it are done once the caller kicked the threads
    let done = TAIL.load(Ordering::Acquire) >= head;
    (dropped, done.then_some(counted))
}

/// [`drain_counted`] with the invalidation as a function (`(0, u64::MAX)`: drop everything).
fn drain_with(mut invalidate: impl FnMut(u64, u64) -> bool) -> bool {
    // FORCE before HEAD: a FORCE set after this swap stays for the next drain, and every
    // producer that set one before it claimed its index before the head read below, so the
    // full drop here covers it and the tail moves past it. (Read the other way round, a
    // producer j >= head whose slot was busy could have its FORCE consumed here with the tail
    // left at or below j: its never-published slot then kept `pending` true until STUCK_NS.)
    let mut flush_all = FORCE.swap(false, Ordering::AcqRel);
    #[cfg(test)]
    tests::between_force_and_head();
    let head = HEAD.load(Ordering::Acquire);
    let mut tail = TAIL.load(Ordering::Acquire);
    let mut dropped = false;
    while tail < head {
        if head - tail > N {
            // lapped: producers still writing reused slots must ask for another full drop
            GIVEUP.fetch_add(1, Ordering::SeqCst);
            flush_all = true;
            break;
        }
        let k = (tail % N) as usize;
        let s = SEQ[k].load(Ordering::SeqCst);
        if s < tail + 1 || (s == BUSY && HEAD.load(Ordering::Acquire) - tail <= N) {
            // claimed, not published yet: wait for it, but not forever
            let now = now_ns();
            let since = STUCK_SINCE.load(Ordering::Relaxed);
            if since == 0 {
                STUCK_SINCE.store(now, Ordering::Relaxed);
            } else if now - since >= STUCK_NS {
                GIVEUP.fetch_add(1, Ordering::SeqCst);
                flush_all = true;
            }
            break;
        }
        let (a, n) = (
            ADDR[k].load(Ordering::Acquire),
            LEN[k].load(Ordering::Acquire),
        );
        // the slot's data before its re-check (a producer reusing the slot writes the data
        // first, then the sequence)
        fence(Ordering::Acquire);
        if s != tail + 1
            || SEQ[k].load(Ordering::Acquire) != tail + 1
            || HEAD.load(Ordering::Acquire) - tail > N
        {
            // reused while read, or lapped: as above
            GIVEUP.fetch_add(1, Ordering::SeqCst);
            flush_all = true;
            break;
        }
        STUCK_SINCE.store(0, Ordering::Relaxed);
        dropped |= invalidate(a, n);
        tail += 1;
    }
    if flush_all {
        dropped |= invalidate(0, u64::MAX);
        // Up to the head seen at the start only: a slot claimed after it may be published
        // with no give-up behind it (so no FORCE) after the full drop above; the next drain
        // applies it. (Lapped: slots past `head` that were reused are caught then.)
        tail = head;
        STUCK_SINCE.store(0, Ordering::Relaxed);
    }
    TAIL.store(tail, Ordering::Release);
    dropped
}

/// Kick every thread out of generated code through the host (normal context).
pub(crate) fn kick_all() {
    let f = KICK_ALL.load(Ordering::Acquire);
    if f != 0 {
        // SAFETY: registered by the host with this signature.
        let f: extern "C" fn() = unsafe { std::mem::transmute(f) };
        f();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ring is process-wide: one test at a time, each starting from an empty ring.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    type Hook = Box<dyn FnOnce()>;
    thread_local! {
        /// Run once by the next drain on this thread between its FORCE swap and its head read.
        static BETWEEN: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn between_force_and_head() {
        if let Some(f) = BETWEEN.with(|b| b.borrow_mut().take()) {
            f();
        }
    }

    /// A producer j whose slot is still held by a lapped producer j-N asks for a full drop
    /// (FORCE) and publishes nothing; j-N then publishes its old index. When that happens
    /// while a drain runs, the drain either covers j (its head is past j) or leaves FORCE for
    /// the next one: two drains empty the ring, no slot waits for the STUCK_NS give-up.
    #[test]
    fn force_from_a_busy_slot_is_not_lost_by_a_running_drain() {
        let _g = fresh();
        let s0 = HEAD.fetch_add(1, Ordering::SeqCst); // the stale producer's claim...
        let k = (s0 % N) as usize;
        let cur = SEQ[k].load(Ordering::SeqCst);
        assert!(
            SEQ[k]
                .compare_exchange(cur, BUSY, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        ); // ...and its slot, then it is preempted
        for j in 1..N {
            push(0x20_0000 + (j << 12), 1);
        }
        BETWEEN.with(|b| {
            *b.borrow_mut() = Some(Box::new(move || {
                // producer s0 + N lands on the busy slot: FORCE, nothing published
                push(0xbad_0000, 1);
                assert!(FORCE.load(Ordering::SeqCst));
                // the stale producer finishes its old index
                fill_late(s0, k);
            }))
        });
        let first = drained();
        assert!(!first.is_empty());
        let _ = drained();
        assert!(!pending(), "the ring waits for a give-up");
        push(0x7000, 0x70);
        assert_eq!(drained(), vec![(0x7000, 0x70)]);
    }

    /// The rest of a stale producer's [`fill`] after its CAS to BUSY (index `i`, slot `k`).
    fn fill_late(i: u64, k: usize) {
        fence(Ordering::Release);
        ADDR[k].store(0x5_0000, Ordering::Release);
        LEN[k].store(1, Ordering::Release);
        SEQ[k].store(i + 1, Ordering::SeqCst);
        if HEAD.load(Ordering::SeqCst) - i >= N {
            FORCE.store(true, Ordering::Release);
        }
    }

    fn fresh() -> std::sync::MutexGuard<'static, ()> {
        let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        drain_with(|_, _| true);
        FORCE.store(false, Ordering::SeqCst);
        STUCK_SINCE.store(0, Ordering::SeqCst);
        g
    }

    fn drained() -> Vec<(u64, u64)> {
        let mut v = Vec::new();
        drain_with(|a, n| {
            v.push((a, n));
            true
        });
        v
    }

    #[test]
    fn ranges_in_order_and_a_lap_drops_all() {
        let _g = fresh();
        push(0x1000, 0x10);
        push(0x2000, 0x20);
        assert_eq!(drained(), vec![(0x1000, 0x10), (0x2000, 0x20)]);
        assert!(!pending());
        // more than the ring holds: one full drop, and the epoch moves
        let e = GIVEUP.load(Ordering::SeqCst);
        for k in 0..N + 5 {
            push(k << 12, 1);
        }
        assert_eq!(drained(), vec![(0, u64::MAX)]);
        assert!(GIVEUP.load(Ordering::SeqCst) > e);
        assert!(!pending());
    }

    /// A producer preempted between its claim and its writes while the ring lapped (a newer
    /// entry published in its slot) writes nothing late: the drain never applies a torn
    /// range, and the late producer's FORCE drops everything.
    #[test]
    fn late_writer_in_a_reused_slot_writes_nothing() {
        let _g = fresh();
        let epoch = GIVEUP.load(Ordering::SeqCst);
        let stale = HEAD.fetch_add(1, Ordering::SeqCst); // claimed, then preempted
        for k in 1..=N {
            push(k << 12, 1); // the last one reuses the stale producer's slot
        }
        // the drain sees the ring lapped (the stale slot unpublished at the tail)
        assert_eq!(drained(), vec![(0, u64::MAX)]);
        push(0x5000, 0x50);
        // the stale producer resumes: its slot holds a newer index, so it writes nothing
        fill(stale, epoch, 0xdead_0000, 0xdead);
        let k = (stale % N) as usize;
        assert_ne!(ADDR[k].load(Ordering::SeqCst), 0xdead_0000);
        assert!(FORCE.load(Ordering::SeqCst));
        let v = drained();
        assert!(v.iter().all(|&(a, _)| a != 0xdead_0000), "{v:x?}");
        assert_eq!(v.last(), Some(&(0, u64::MAX)));
        assert!(!pending());
    }

    /// An entry claimed and never written (its producer killed) is given up after STUCK_NS:
    /// one full drop, the epoch moves, and the ring works on.
    #[test]
    fn unpublished_entry_is_given_up() {
        let _g = fresh();
        let e = GIVEUP.load(Ordering::SeqCst);
        HEAD.fetch_add(1, Ordering::SeqCst); // claimed, never filled
        push(0x3000, 0x30);
        assert!(drained().is_empty()); // waits for it
        assert!(pending());
        std::thread::sleep(std::time::Duration::from_nanos(STUCK_NS + 10_000_000));
        assert_eq!(drained(), vec![(0, u64::MAX)]);
        assert!(GIVEUP.load(Ordering::SeqCst) > e);
        assert!(!pending());
        push(0x4000, 0x40);
        assert_eq!(drained(), vec![(0x4000, 0x40)]);
    }

    /// A stale producer took its slot (BUSY) and is preempted; the ring laps and the newer
    /// producer of that slot finds it busy: it writes nothing and forces a full drop; the stale
    /// one publishes late and also forces one. Nothing torn is applied, nothing is lost.
    #[test]
    fn stale_writer_holding_the_slot_then_newer_producer() {
        let _g = fresh();
        let epoch = GIVEUP.load(Ordering::SeqCst);
        let stale = HEAD.fetch_add(1, Ordering::SeqCst);
        let k = (stale % N) as usize;
        // the stale producer's first steps (fill up to its writes)
        let cur = SEQ[k].load(Ordering::SeqCst);
        assert!(cur != BUSY && cur <= stale);
        assert!(
            SEQ[k]
                .compare_exchange(cur, BUSY, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        );
        fence(Ordering::Release);
        ADDR[k].store(0xdead_0000, Ordering::Release);
        // the ring laps; the newer producer of slot k finds it busy
        for j in 1..=N {
            push(0x10_0000 + (j << 12), 1);
        }
        assert!(FORCE.load(Ordering::SeqCst));
        assert_eq!(ADDR[k].load(Ordering::SeqCst), 0xdead_0000);
        // the stale producer finishes and publishes its own (old) index
        LEN[k].store(0xdead, Ordering::Release);
        SEQ[k].store(stale + 1, Ordering::SeqCst);
        let v = drained();
        assert_eq!(v, vec![(0, u64::MAX)], "{v:x?}");
        let _ = epoch;
        assert!(!pending());
        push(0x6000, 0x60);
        assert_eq!(drained(), vec![(0x6000, 0x60)]);
    }

    /// Producers on several threads, one drainer: every applied range is one a producer pushed
    /// (never a torn pair), and nothing is lost: each push's range is applied, or covered by a
    /// full drop made after the push started (the memory changed before it: a drop after that
    /// covers it, even when the push publishes later). Not "after the push returned": a drain
    /// that read the head after a push's claim but before its publish skips the entry, and its
    /// full drop (which can be made before the push returns) is what covers it; the old clock
    /// counted that as lost (2026-10-18, under load, each producer's last push). Fast producers
    /// lap the ring (full drops cover most). Paced producers (`window`) push only while fewer
    /// than `window` entries wait for the drain, so the ring cannot lap however the threads are
    /// scheduled, and there the ranges themselves must arrive. Returns (pushes, applied, full
    /// drops).
    fn stress(spin: u32, window: Option<u64>) -> (usize, usize, usize) {
        const KEY: u64 = 0x5bd1_e995_0000_0000;
        // a clock: a push takes a stamp before it starts, a full drop one when it is made
        static STAMP: AtomicU64 = AtomicU64::new(1);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let producers: Vec<_> = (0..4u64)
            .map(|t| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut done = Vec::new();
                    let mut k = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        if window.is_some_and(|w| {
                            // the tail first: the head read after it is never behind it
                            let tail = TAIL.load(Ordering::SeqCst);
                            HEAD.load(Ordering::SeqCst) - tail >= w
                        }) {
                            std::thread::yield_now();
                            continue;
                        }
                        let a = (t << 40) | (k << 12);
                        let at = STAMP.fetch_add(1, Ordering::SeqCst);
                        push(a, a ^ KEY);
                        done.push((a, at));
                        for _ in 0..spin {
                            std::hint::spin_loop();
                        }
                        k += 1;
                    }
                    done
                })
            })
            .collect();
        let mut applied = std::collections::HashSet::new();
        let mut full_drops: Vec<u64> = Vec::new(); // when each full drop was made
        let mut drain_once = |applied: &mut std::collections::HashSet<u64>| {
            drain_with(|a, n| {
                if (a, n) == (0, u64::MAX) {
                    full_drops.push(STAMP.fetch_add(1, Ordering::SeqCst));
                } else {
                    assert_eq!(n, a ^ KEY, "torn range {a:#x} {n:#x}");
                    applied.insert(a);
                }
                true
            });
        };
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_millis(300) {
            drain_once(&mut applied);
        }
        stop.store(true, Ordering::Relaxed);
        let pushed: Vec<(u64, u64)> = producers
            .into_iter()
            .flat_map(|p| p.join().unwrap())
            .collect();
        drain_once(&mut applied);
        drain_once(&mut applied);
        assert!(!pending());
        let last_full = full_drops.iter().copied().max().unwrap_or(0);
        let lost: Vec<_> = pushed
            .iter()
            .filter(|&&(a, at)| !applied.contains(&a) && last_full <= at)
            .take(4)
            .collect();
        assert!(
            lost.is_empty(),
            "lost {lost:x?} ({} pushes, {} applied, {} full drops)",
            pushed.len(),
            applied.len(),
            full_drops.len()
        );
        assert!(!applied.is_empty());
        (pushed.len(), applied.len(), full_drops.len())
    }

    #[test]
    fn stress_fast_producers() {
        let _g = fresh();
        stress(0, None);
    }

    #[test]
    fn stress_paced_producers() {
        let _g = fresh();
        // at most N / 2 waiting, plus one push per producer past the check: never a lap
        let (pushes, applied, full) = stress(3000, Some(N / 2));
        // stress() already asserted that nothing was lost. Here: the ranges themselves keep
        // arriving, so a lost range is not hidden by full drops. The window keeps the drainer's
        // scheduling out of it: paced by the clock alone, a drainer descheduled for a time slice
        // (five threads on four CPUs, more under qemu beside the pregate's other streams) let
        // the producers lap the ring, and full drops covered up to 82 % (FLK2). So only the
        // drain itself can fail the bound: correct code applies every range (1.000 in 200 qemu
        // runs, 100 of them loaded), while a drain that gives an unpublished slot up early, or
        // counts a few waiting entries as a lap, applies 0.63 to 0.97 of them (FLK2 mutants).
        assert!(
            applied * 100 >= pushes * 99,
            "{pushes} pushes, {applied} applied, {full} full drops"
        );
    }
}
