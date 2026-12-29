// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The bookkeeping behind IO1 part a's queue depths (pure; tested): which handles are bound to a
//! completion port, which reads on them still wait for the app to remove their completion, and
//! each thread's window of recent reads on handles that are not.
//!
//! Fixed arrays of atomics, no malloc, no lock: every operation is a few loads and one
//! compare-exchange on the slot it changes, so a thread that dies mid-call leaves no lock held.

use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

pub const SLOTS: usize = 256;
/// The completion value's bits a slot keeps (user-mode pointers fit in 48 bits on every host).
pub const MASK48: u64 = (1 << 48) - 1;
/// A slot's time stamp counts units of 2^25 ns (about 33.5 ms) in its top 16 bits.
const TICK_SHIFT: u32 = 25;
/// A tracked read whose completion the app has not removed after about 2 s is dropped.
pub const AGE_TICKS: u64 = 60;
/// Slots each insertion checks for age, at a cursor that walks the table.
const SWEEP: usize = 8;

fn stamp(now_ns: u64) -> u64 {
    (now_ns >> TICK_SHIFT) & 0xffff
}

fn age(slot: u64, now_ns: u64) -> u64 {
    stamp(now_ns).wrapping_sub(slot >> 48) & 0xffff
}

fn home(key: u64) -> usize {
    ((key >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize % SLOTS
}

/// What one insertion found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Inserted {
    /// Tracked reads waiting for removal, this one included (at least 1).
    pub depth: u32,
    /// The value was already tracked (the app reused its OVERLAPPED before this process saw the
    /// completion removed): its time is renewed.
    pub reused: bool,
    /// No free slot: not tracked.
    pub full: bool,
    /// Slots the sweep dropped for age.
    pub evicted: u32,
    /// The depth's wall time up to this change.
    pub wall: Wall,
}

/// Wall time the tracked depth held before a change, in [`qd_bucket`]'s bucket of that depth
/// (None at depth 0, or for the first change). Every interval goes to exactly one change, so
/// the sum over threads is the process's wall time at each depth.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Wall {
    pub bucket: Option<u32>,
    pub ns: u64,
}

/// The reads whose completions the app has not removed yet, keyed by completion value (the
/// OVERLAPPED's address for kernelbase's ReadFile), process-wide: the queue depth the device
/// would see on Windows, counted from the app's side.
pub struct Track {
    slots: [AtomicU64; SLOTS],
    live: Line<AtomicI32>,
    cursor: Line<AtomicU32>,
    /// Time of the last change (ns; 0 = none yet).
    last: Line<AtomicU64>,
}

/// One value on its own 128-byte line (Apple silicon's line size), so the counters every
/// completion thread writes do not share a line with each other or with the slots.
#[repr(align(128))]
struct Line<T>(T);

impl<T> core::ops::Deref for Line<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl Default for Track {
    fn default() -> Track {
        Track::new()
    }
}

impl Track {
    pub const fn new() -> Track {
        Track {
            slots: [const { AtomicU64::new(0) }; SLOTS],
            live: Line(AtomicI32::new(0)),
            cursor: Line(AtomicU32::new(0)),
            last: Line(AtomicU64::new(0)),
        }
    }

    /// Closes the interval since the last change at the current depth (called before a change).
    fn tick(&self, now_ns: u64) -> Wall {
        let prev = self.last.swap(now_ns, Ordering::Relaxed);
        let d = self.depth();
        if prev == 0 || d == 0 {
            return Wall::default();
        }
        Wall {
            bucket: Some(qd_bucket(d)),
            ns: now_ns.saturating_sub(prev),
        }
    }

    /// Tracked reads (a racing removal can make the count briefly negative: read as 0).
    pub fn depth(&self) -> u32 {
        self.live.load(Ordering::Relaxed).max(0) as u32
    }

    /// Tracks a read whose completion value is `value` (nonzero in its low 48 bits).
    pub fn insert(&self, value: u64, now_ns: u64) -> Inserted {
        let key = value & MASK48;
        let wall = self.tick(now_ns);
        let mut r = Inserted {
            evicted: self.sweep(now_ns),
            wall,
            ..Inserted::default()
        };
        let new = key | stamp(now_ns) << 48;
        let h = home(key);
        // a reused OVERLAPPED usually sits in its home slot: checked before the full scan
        let at_home = &self.slots[h];
        let cur = at_home.load(Ordering::Relaxed);
        if cur != 0
            && cur & MASK48 == key
            && at_home
                .compare_exchange(cur, new, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            r.reused = true;
            r.depth = self.depth().max(1);
            return r;
        }
        for s in &self.slots {
            let cur = s.load(Ordering::Relaxed);
            if cur != 0
                && cur & MASK48 == key
                && s.compare_exchange(cur, new, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                r.reused = true;
                r.depth = self.depth().max(1);
                return r;
            }
        }
        for i in 0..SLOTS {
            let s = &self.slots[(h + i) % SLOTS];
            if s.load(Ordering::Relaxed) == 0
                && s.compare_exchange(0, new, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                r.depth = (self.live.fetch_add(1, Ordering::Relaxed) + 1).max(1) as u32;
                return r;
            }
        }
        r.full = true;
        r.depth = self.depth() + 1;
        r
    }

    /// The app removed the completion with value `value`: true when it was tracked here.
    pub fn remove(&self, value: u64, now_ns: u64) -> (bool, Wall) {
        let key = value & MASK48;
        if key == 0 || self.live.load(Ordering::Relaxed) <= 0 {
            return (false, Wall::default());
        }
        let w = self.tick(now_ns);
        for s in &self.slots {
            let cur = s.load(Ordering::Relaxed);
            if cur != 0
                && cur & MASK48 == key
                && s.compare_exchange(cur, 0, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                self.live.fetch_sub(1, Ordering::Relaxed);
                return (true, w);
            }
        }
        (false, w)
    }

    fn sweep(&self, now_ns: u64) -> u32 {
        let c = self.cursor.fetch_add(SWEEP as u32, Ordering::Relaxed) as usize;
        let mut n = 0;
        for i in 0..SWEEP {
            let s = &self.slots[(c + i) % SLOTS];
            let cur = s.load(Ordering::Relaxed);
            if cur != 0
                && age(cur, now_ns) > AGE_TICKS
                && s.compare_exchange(cur, 0, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                self.live.fetch_sub(1, Ordering::Relaxed);
                n += 1;
            }
        }
        n
    }
}

/// Handles bound to a completion port, as (mirror generation, handle value) so that a closed
/// handle's reused value is not taken for the bound one. Closed handles' keys are never removed
/// (no close hook): when full, a key the caller says is stale is replaced.
pub struct BoundSet {
    slots: [AtomicU64; SLOTS],
}

impl Default for BoundSet {
    fn default() -> BoundSet {
        BoundSet::new()
    }
}

impl BoundSet {
    pub const fn new() -> BoundSet {
        BoundSet {
            slots: [const { AtomicU64::new(0) }; SLOTS],
        }
    }

    /// Never 0 for a real handle (handle values are nonzero).
    pub fn key(handle: u32, hgen: u32) -> u64 {
        (hgen as u64) << 32 | handle as u64
    }

    pub fn contains(&self, key: u64) -> bool {
        key != 0 && self.slots.iter().any(|s| s.load(Ordering::Relaxed) == key)
    }

    /// Adds `key`: true when it was not there and found room (a free slot, or one whose key
    /// `stale` says no longer names a live handle).
    pub fn insert(&self, key: u64, stale: &dyn Fn(u64) -> bool) -> bool {
        if key == 0 || self.contains(key) {
            return false;
        }
        let h = home(key << 3);
        for i in 0..SLOTS {
            let s = &self.slots[(h + i) % SLOTS];
            if s.load(Ordering::Relaxed) == 0
                && s.compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                return true;
            }
        }
        self.slots.iter().any(|s| {
            let cur = s.load(Ordering::Relaxed);
            cur != 0
                && stale(cur)
                && s.compare_exchange(cur, key, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
        })
    }
}

pub const WINDOW: usize = 32;

/// One thread's recent overlapped reads on handles not bound to a port (completed through an
/// event, an APC or GetOverlappedResult), keyed by OVERLAPPED. Wine completes them before the
/// call returns and the app's check of the OVERLAPPED makes no system call, so their retirement
/// is not seen. The window assumes the app reuses an OVERLAPPED only after the reads issued
/// before its previous use are retired (first in, first out): a key seen again drops itself and
/// every older key. So it is an upper bound on the depth Windows would see (an app that waits on
/// each read in turn but rotates its OVERLAPPEDs reads as the rotation's length).
#[derive(Clone, Copy)]
pub struct Window {
    keys: [u64; WINDOW],
    len: u8,
}

impl Default for Window {
    fn default() -> Window {
        Window::new()
    }
}

impl Window {
    pub const fn new() -> Window {
        Window {
            keys: [0; WINDOW],
            len: 0,
        }
    }

    /// Records a read keyed `key`: the depth it joins (1..=WINDOW).
    pub fn push(&mut self, key: u64) -> u32 {
        let mut n = self.len as usize;
        if let Some(i) = self.keys[..n].iter().position(|&k| k == key) {
            self.keys.copy_within(i + 1..n, 0);
            n -= i + 1;
        } else if n == WINDOW {
            self.keys.copy_within(1..WINDOW, 0);
            n -= 1;
        }
        self.keys[n] = key;
        self.len = (n + 1) as u8;
        self.len as u32
    }
}

/// Histogram bucket of a requested size: <=4K, <=16K, <=64K, <=256K, <=1M, <=4M, more.
pub fn size_bucket(len: u32) -> u32 {
    match len {
        0..=0x1000 => 0,
        0x1001..=0x4000 => 1,
        0x4001..=0x1_0000 => 2,
        0x1_0001..=0x4_0000 => 3,
        0x4_0001..=0x10_0000 => 4,
        0x10_0001..=0x40_0000 => 5,
        _ => 6,
    }
}

/// Histogram bucket of a queue depth: 1, 2, 3, 4-7, 8-15, 16-31, 32+.
pub fn qd_bucket(depth: u32) -> u32 {
    match depth {
        0..=1 => 0,
        2 => 1,
        3 => 2,
        4..=7 => 3,
        8..=15 => 4,
        16..=31 => 5,
        _ => 6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    #[test]
    fn port_depth_counts_reads_until_their_completion_is_removed() {
        let t = Track::new();
        assert_eq!(t.insert(0x1000, S).depth, 1);
        assert_eq!(t.insert(0x2000, S).depth, 2);
        assert_eq!(t.insert(0x3000, S).depth, 3);
        assert!(t.remove(0x2000, S).0);
        assert!(!t.remove(0x2000, S).0);
        assert!(!t.remove(0x9000, S).0);
        assert_eq!(t.depth(), 2);
        assert_eq!(t.insert(0x4000, S).depth, 3);
        assert!(t.remove(0x1000, S).0 && t.remove(0x3000, S).0 && t.remove(0x4000, S).0);
        assert_eq!(t.depth(), 0);
        assert!(!t.remove(0x1000, S).0);
    }

    #[test]
    fn the_shared_counters_sit_on_their_own_lines() {
        let t = Track::new();
        let at = |p: *const u8| p as usize;
        let slots_end = at(t.slots.as_ptr().cast()) + core::mem::size_of_val(&t.slots);
        let lines = [
            at((&*t.live as *const AtomicI32).cast()),
            at((&*t.cursor as *const AtomicU32).cast()),
            at((&*t.last as *const AtomicU64).cast()),
        ];
        for (i, a) in lines.iter().enumerate() {
            assert_eq!(a % 128, 0);
            assert!(*a >= slots_end || a + 128 <= at(t.slots.as_ptr().cast()));
            for b in &lines[i + 1..] {
                assert!(a.abs_diff(*b) >= 128);
            }
        }
    }

    #[test]
    fn a_reused_overlapped_renews_its_slot() {
        let t = Track::new();
        t.insert(0x1000, S);
        let r = t.insert(0x1000, S);
        assert!(r.reused && !r.full);
        assert_eq!(r.depth, 1);
        assert_eq!(t.depth(), 1);
    }

    #[test]
    fn only_the_low_48_bits_are_kept() {
        let t = Track::new();
        t.insert(0xffff_0000_0000_1000, S);
        assert!(t.remove(0x1000, S).0);
    }

    #[test]
    fn completions_never_removed_age_out() {
        let t = Track::new();
        for i in 1..=8u64 {
            t.insert(i << 12, S);
        }
        assert_eq!(t.depth(), 8);
        let later = 4 * S;
        let mut evicted = 0;
        for i in 0..(SLOTS / SWEEP) as u64 {
            evicted += t.insert((1000 + i) << 12, later).evicted;
        }
        assert_eq!(evicted, 8);
        assert_eq!(t.depth(), (SLOTS / SWEEP) as u32);
        assert_eq!(t.insert(0x0777_7000, later + S / 10).evicted, 0);
    }

    #[test]
    fn a_full_table_tracks_nothing_more_and_says_so() {
        let t = Track::new();
        for i in 1..=SLOTS as u64 {
            assert!(!t.insert(i << 12, S).full);
        }
        let r = t.insert(0xdead_0000, S);
        assert!(r.full);
        assert_eq!(r.depth, SLOTS as u32 + 1);
        assert_eq!(t.depth(), SLOTS as u32);
    }

    #[test]
    fn the_age_survives_the_stamp_wrapping() {
        let wrap = 1u64 << (TICK_SHIFT + 16);
        let t = Track::new();
        t.insert(0x1000, wrap - (1 << TICK_SHIFT));
        assert_eq!(t.insert(0x2000, wrap).depth, 2);
        let s = t
            .slots
            .iter()
            .map(|s| s.load(Ordering::Relaxed))
            .find(|&v| v & MASK48 == 0x1000);
        assert_eq!(age(s.unwrap(), wrap), 1);
    }

    #[test]
    fn eight_threads_insert_and_remove_without_losing_count() {
        static T: Track = Track::new();
        let hs: Vec<_> = (0..8u64)
            .map(|th| {
                std::thread::spawn(move || {
                    for round in 0..2000u64 {
                        let v = (th << 40) | ((round % 16) + 1) << 12;
                        T.insert(v, S);
                        assert!(T.remove(v, S).0);
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(T.depth(), 0);
        assert!(T.slots.iter().all(|s| s.load(Ordering::Relaxed) == 0));
    }

    #[test]
    fn bound_handles_are_told_apart_by_generation() {
        let b = BoundSet::new();
        let k = BoundSet::key(0x44, 7);
        assert!(!b.contains(k));
        assert!(b.insert(k, &|_| false));
        assert!(!b.insert(k, &|_| false));
        assert!(b.contains(k));
        assert!(!b.contains(BoundSet::key(0x44, 8)));
        assert!(!b.insert(0, &|_| true) && !b.contains(0));
    }

    #[test]
    fn a_full_bound_set_replaces_only_a_stale_key() {
        let b = BoundSet::new();
        for h in 1..=SLOTS as u32 {
            assert!(b.insert(BoundSet::key(h << 2, 1), &|_| false));
        }
        let k = BoundSet::key(0x9990, 2);
        assert!(
            !b.insert(k, &|_| false),
            "no stale key: the live bindings stay"
        );
        assert!(!b.contains(k));
        let dead = BoundSet::key(7 << 2, 1);
        assert!(b.insert(k, &|old| old == dead));
        assert!(b.contains(k) && !b.contains(dead));
        assert!(b.contains(BoundSet::key(8 << 2, 1)));
    }

    #[test]
    fn wall_time_goes_to_the_depth_it_was_spent_at() {
        let t = Track::new();
        let ms = 1_000_000;
        assert_eq!(t.insert(0x1000, S).wall, Wall::default());
        assert_eq!(
            t.insert(0x2000, S + 3 * ms).wall,
            Wall {
                bucket: Some(0),
                ns: 3 * ms
            }
        );
        for (i, v) in [0x3000u64, 0x4000].iter().enumerate() {
            let w = t.insert(*v, S + (4 + i as u64) * ms).wall;
            assert_eq!(w.bucket, Some(1 + i as u32));
        }
        // 4 outstanding for 10 ms, then the app drains them
        let (hit, w) = t.remove(0x1000, S + 15 * ms);
        assert!(hit);
        assert_eq!(
            w,
            Wall {
                bucket: Some(3),
                ns: 10 * ms
            }
        );
        for v in [0x2000u64, 0x3000, 0x4000] {
            assert!(t.remove(v, S + 16 * ms).0);
        }
        // idle time (depth 0) is not counted
        assert_eq!(t.insert(0x5000, S + 100 * ms).wall, Wall::default());
        // a removal that finds nothing at depth 0 closes nothing
        let t2 = Track::new();
        assert_eq!(t2.remove(0x1000, S), (false, Wall::default()));
    }

    #[test]
    fn window_one_overlapped_reused_is_depth_one() {
        let mut w = Window::new();
        for _ in 0..10 {
            assert_eq!(w.push(0xa0), 1);
        }
    }

    #[test]
    fn window_a_burst_then_a_rotation_keeps_its_depth() {
        let mut w = Window::new();
        let keys = [0xa0, 0xb0, 0xc0, 0xd0];
        assert_eq!(keys.map(|k| w.push(k)), [1, 2, 3, 4]);
        for _ in 0..3 {
            assert_eq!(keys.map(|k| w.push(k)), [4, 4, 4, 4]);
        }
    }

    #[test]
    fn window_a_burst_then_sequential_reads_drops_back_to_one() {
        let mut w = Window::new();
        for k in 1..=8u64 {
            w.push(k);
        }
        assert_eq!(w.push(0x100), 9);
        assert_eq!(w.push(0x100), 1);
        assert_eq!(w.push(0x100), 1);
    }

    #[test]
    fn window_caps_at_its_size() {
        let mut w = Window::new();
        for k in 1..=WINDOW as u64 + 10 {
            assert_eq!(w.push(k), (k as u32).min(WINDOW as u32));
        }
        // keys 11..=42 are kept: 11 is the oldest, 10 is gone
        assert_eq!(w.push(11), WINDOW as u32);
        assert_eq!(w.push(10), WINDOW as u32);
    }

    #[test]
    fn buckets() {
        assert_eq!(
            [
                0,
                4096,
                4097,
                16384,
                65536,
                65537,
                262144,
                1 << 20,
                (1 << 20) + 1,
                4 << 20,
                u32::MAX
            ]
            .map(size_bucket),
            [0, 0, 1, 1, 2, 3, 3, 4, 5, 5, 6]
        );
        assert_eq!(
            [0, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 1000].map(qd_bucket),
            [0, 0, 1, 2, 3, 3, 4, 4, 5, 5, 6, 6]
        );
    }
}
