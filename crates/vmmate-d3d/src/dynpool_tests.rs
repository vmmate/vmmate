//! Host tests of the dynamic-buffer pool (`dynpool`): a simulated GPU with fences, an
//! executor model that catches stale wraps, and a checksum of every region the GPU may still
//! read.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::*;
use crate::fasthash::FastMap;

const K: usize = 1 << 10;

unsafe fn no_free(_: *mut u8, _: usize) {}

/// Page-aligned memory whose freed addresses come back first (as VirtualAlloc reuses them).
struct Arena {
    _backing: Vec<Box<[u8]>>,
    free: FastMap<usize, Vec<usize>>,
    /// Allocation count per address (an executor wrap is of one generation).
    gens: FastMap<u64, u64>,
    allocs: usize,
}

impl Arena {
    fn new() -> Arena {
        Arena {
            _backing: Vec::new(),
            free: FastMap::default(),
            gens: FastMap::default(),
            allocs: 0,
        }
    }
    fn alloc(&mut self, len: usize) -> Option<Mapping> {
        let p = match self.free.get_mut(&len).and_then(Vec::pop) {
            Some(p) => p,
            None => {
                let b = vec![0u8; len + PAGE].into_boxed_slice();
                let p = (b.as_ptr() as usize).next_multiple_of(PAGE);
                self._backing.push(b);
                p
            }
        };
        self.allocs += 1;
        *self.gens.entry(p as u64).or_default() += 1;
        // SAFETY: `len` bytes inside a backing block the arena keeps for its life.
        Some(unsafe { Mapping::from_raw(p as *mut u8, len, no_free) })
    }
    fn free(&mut self, m: Mapping) {
        self.free
            .entry(m.len())
            .or_default()
            .push(m.as_ptr() as usize);
    }
}

/// A GPU read recorded by a draw: the bytes must not change before `fence` completes.
struct Read {
    fence: u64,
    addr: usize,
    len: usize,
    sum: u64,
}

fn sum(addr: usize, len: usize) -> u64 {
    // SAFETY: tests read regions that are alive (retired memory is kept until its fence).
    let s = unsafe { std::slice::from_raw_parts(addr as *const u8, len) };
    s.iter()
        .enumerate()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, (i, &b)| {
            (h ^ (b as u64 + i as u64)).wrapping_mul(0x100_0000_01b3)
        })
}

/// The recorder and executor as the pool sees them.
struct Fake {
    fence: u64,
    pending: bool,
    /// A draw left a render pass open.
    pass: bool,
    /// Waits time out (a lost GPU).
    lost: bool,
    /// The command stream is broken.
    broken: bool,
    done: u64,
    submits: u32,
    waits: Vec<u64>,
    switches: Vec<(u32, u64)>,
    retired: VecDeque<(u64, Mapping)>,
    arena: Arc<Mutex<Arena>>,
    /// The executor's wrap cache: address -> (owner, generation).
    cache: FastMap<u64, (u32, u64)>,
    reads: Vec<Read>,
    /// Buffer -> the region the executor reads for it.
    bound: FastMap<u32, (usize, usize)>,
}

impl Fake {
    fn new() -> Fake {
        Fake {
            fence: 0,
            pending: false,
            pass: false,
            lost: false,
            broken: false,
            done: 0,
            submits: 0,
            waits: Vec::new(),
            switches: Vec::new(),
            retired: VecDeque::new(),
            arena: Arc::new(Mutex::new(Arena::new())),
            cache: FastMap::default(),
            reads: Vec::new(),
            bound: FastMap::default(),
        }
    }
    /// A draw reading buffer `id` (its first `len` bytes).
    fn draw(&mut self, id: u32, len: usize) {
        self.pending = true;
        self.pass = true;
        if let Some(&(addr, _)) = self.bound.get(&id) {
            let fence = self.work();
            self.reads.push(Read {
                fence,
                addr,
                len,
                sum: sum(addr, len),
            });
        }
    }
    /// The GPU completes everything up to `v` (at most what was submitted).
    fn complete(&mut self, v: u64) {
        let v = v.min(self.fence);
        if v <= self.done {
            return;
        }
        self.done = v;
        for r in self.reads.iter().filter(|r| r.fence <= v) {
            assert_eq!(
                sum(r.addr, r.len),
                r.sum,
                "a region changed before the GPU finished reading it (fence {})",
                r.fence
            );
        }
        self.reads.retain(|r| r.fence > v);
        while self.retired.front().is_some_and(|(f, _)| *f <= v) {
            let (_, m) = self.retired.pop_front().unwrap();
            self.arena.lock().unwrap().free(m);
        }
    }
    fn complete_all(&mut self) {
        self.complete(self.fence);
    }
    /// The buffer's Destroy executed: the executor forgets its wraps.
    fn destroy(&mut self, id: u32) {
        self.pending = true;
        self.cache.retain(|_, (o, _)| *o != id);
        self.bound.remove(&id);
    }
}

impl Timeline for Fake {
    fn completed(&self) -> u64 {
        self.done
    }
    fn submitted(&self) -> u64 {
        self.fence
    }
    fn work(&self) -> u64 {
        self.fence + u64::from(self.pending)
    }
    fn submit(&mut self) {
        self.fence += 1;
        self.pending = false;
        self.pass = false;
        self.submits += 1;
    }
    fn wait(&mut self, value: u64) -> bool {
        if self.fence < value {
            self.submit();
        }
        self.waits.push(value);
        if self.lost {
            return false;
        }
        self.complete(value);
        true
    }
    fn pass_open(&self) -> bool {
        self.pass
    }
    fn broken(&self) -> bool {
        self.broken
    }
    fn switch(&mut self, id: u32, mem: &Mapping) {
        self.pending = true;
        let addr = mem.as_ptr() as u64;
        let g = self.arena.lock().unwrap().gens[&addr];
        match self.cache.get(&addr) {
            Some(&(o, cg)) if o == id => assert_eq!(cg, g, "stale executor wrap for buffer {id}"),
            _ => {
                self.cache.insert(addr, (id, g));
            }
        }
        self.switches.push((id, addr));
        self.bound.insert(id, (mem.as_ptr() as usize, mem.len()));
    }
    fn retire(&mut self, mem: Mapping) {
        let f = self.work();
        self.retired.push_back((f, mem));
    }
}

/// One map, regions from the fake's arena.
fn map_with(
    b: &mut PoolBuf,
    pool: &mut Pool,
    g: &mut Fake,
    discard: bool,
    initial: &[u8],
) -> (*mut u8, Option<How>) {
    let arena = g.arena.clone();
    b.map(pool, g, discard, initial, &mut |len| {
        arena.lock().unwrap().alloc(len)
    })
    .expect("a region")
}

fn map(b: &mut PoolBuf, pool: &mut Pool, g: &mut Fake, discard: bool) -> (*mut u8, Option<How>) {
    map_with(b, pool, g, discard, &[])
}

fn allocs(g: &Fake) -> usize {
    g.arena.lock().unwrap().allocs
}

fn write(p: *mut u8, len: usize, v: u8) {
    // SAFETY: `p` is a mapped region of at least `len` bytes.
    unsafe { std::ptr::write_bytes(p, v, len) };
}

const LEN: usize = 64 * K;

#[test]
fn classes_cover_and_waste_under_an_eighth() {
    assert_eq!(class_of(0), PAGE);
    assert_eq!(class_of(1), PAGE);
    assert_eq!(class_of(PAGE), PAGE);
    assert_eq!(class_of(PAGE + 1), 2 * PAGE);
    assert_eq!(class_of(15 * PAGE), 15 * PAGE);
    assert_eq!(class_of(17 * PAGE), 18 * PAGE);
    assert_eq!(class_of(33 * PAGE), 36 * PAGE);
    for pages in 1..100_000usize {
        let c = class_of(pages * PAGE) / PAGE;
        assert!(c >= pages, "{pages}");
        assert!((c - pages) * 8 < pages, "{pages} -> {c}");
        assert_eq!(class_of(pages * PAGE - PAGE / 2), class_of(pages * PAGE));
    }
}

#[test]
fn discard_reuses_only_regions_the_gpu_finished() {
    let (mut pool, mut g) = (Pool::default(), Fake::new());
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    let (p0, how) = map(&mut b, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::Grow));
    b.unmap(&mut pool, &mut g);
    g.draw(1, LEN);
    let (p1, _) = map(&mut b, &mut pool, &mut g, true);
    assert_ne!(p0, p1);
    b.unmap(&mut pool, &mut g);
    g.draw(1, LEN);
    // p0 is pinned by unsubmitted work: never handed out again before it completes
    let (p2, how) = map(&mut b, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::Grow));
    assert!(p2 != p0 && p2 != p1);
    b.unmap(&mut pool, &mut g);
    g.submit();
    g.complete_all();
    let (p3, how) = map(&mut b, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::Reuse));
    assert_eq!(p3, p0, "the oldest finished region first");
    assert!(g.waits.is_empty());
}

#[test]
fn no_overwrite_keeps_the_region_and_its_contents() {
    let (mut pool, mut g) = (Pool::default(), Fake::new());
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    let (p, _) = map(&mut b, &mut pool, &mut g, true);
    write(p, LEN, 7);
    b.unmap(&mut pool, &mut g);
    g.draw(1, LEN / 2);
    let switches = g.switches.len();
    let (q, how) = map(&mut b, &mut pool, &mut g, false);
    assert_eq!((q, how), (p, None));
    // SAFETY: the mapped region.
    assert_eq!(unsafe { *q.add(LEN - 1) }, 7);
    // the app writes the half no queued draw reads
    // SAFETY: as above.
    unsafe { std::ptr::write_bytes(q.add(LEN / 2), 9, LEN / 2) };
    b.unmap(&mut pool, &mut g);
    assert_eq!(g.switches.len(), switches, "no switch for NO_OVERWRITE");
    g.submit();
    g.complete_all();
}

#[test]
fn first_map_holds_the_initial_contents_then_zeros() {
    let (mut pool, mut g) = (Pool::default(), Fake::new());
    // a recycled region full of stale bytes
    let mut a = PoolBuf::new(&mut pool, 1, LEN);
    let (p, _) = map(&mut a, &mut pool, &mut g, true);
    write(p, LEN, 0xee);
    a.unmap(&mut pool, &mut g);
    a.retire(&mut pool, &mut g);
    g.destroy(1);
    g.submit();
    g.complete_all();
    let mut b = PoolBuf::new(&mut pool, 2, LEN);
    let (q, how) = map_with(&mut b, &mut pool, &mut g, false, &[1, 2, 3]);
    assert_eq!(how, Some(How::Take));
    assert_eq!(q, p);
    // SAFETY: the mapped region.
    let s = unsafe { std::slice::from_raw_parts(q, LEN) };
    assert_eq!(&s[..3], &[1, 2, 3]);
    assert!(s[3..].iter().all(|&x| x == 0));
}

#[test]
fn discard_before_unmap_keeps_an_unsent_region() {
    let (mut pool, mut g) = (Pool::default(), Fake::new());
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    let (p, _) = map(&mut b, &mut pool, &mut g, true);
    let (q, how) = map(&mut b, &mut pool, &mut g, true);
    assert_eq!((q, how), (p, None), "the GPU never saw it: still free");
}

#[test]
fn region_is_released_after_the_switch_at_unmap() {
    let (mut pool, mut g) = (Pool::default(), Fake::new());
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    let (p0, _) = map(&mut b, &mut pool, &mut g, true);
    b.unmap(&mut pool, &mut g);
    g.submit();
    g.complete_all();
    let (p1, _) = map(&mut b, &mut pool, &mut g, true);
    // between Map and Unmap the executor still reads p0: a draw recorded now reads it
    g.draw(1, LEN);
    let mut other = PoolBuf::new(&mut pool, 2, LEN);
    let (q, _) = map(&mut other, &mut pool, &mut g, true);
    assert_ne!(q, p0, "p0 is not free before the Unmap");
    b.unmap(&mut pool, &mut g);
    assert_eq!(g.switches.last(), Some(&(1, p1 as u64)));
    let f = g.work();
    assert_eq!(f, g.fence + 1, "the fence covers the draw and the switch");
    let c = pool.classes.get(&class_of(LEN)).unwrap();
    let s = c.free.iter().find(|s| s.ptr() == p0).expect("p0 released");
    assert_eq!(s.fence, f);
}

#[test]
fn many_discards_per_submission_never_wait_below_the_budget() {
    let (mut pool, mut g) = (Pool::default(), Fake::new());
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    for i in 0..64 {
        let (p, how) = map(&mut b, &mut pool, &mut g, true);
        assert!(!matches!(how, Some(How::Wait(_))), "discard {i}: {how:?}");
        write(p, LEN, i as u8);
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    assert!(g.waits.is_empty());
    assert_eq!(g.submits, 0);
    assert_eq!(pool.totals.grow, 64);
    g.submit();
    g.complete_all();
}

#[test]
fn a_buffer_gets_its_own_regions_back_first() {
    let (mut pool, mut g) = (Pool::default(), Fake::new());
    let mut a = PoolBuf::new(&mut pool, 1, LEN);
    let mut b = PoolBuf::new(&mut pool, 2, LEN);
    let mut mine: FastMap<u32, Vec<*mut u8>> = FastMap::default();
    for round in 0..20 {
        for (id, buf) in [(1u32, &mut a), (2u32, &mut b)] {
            let (p, how) = map(buf, &mut pool, &mut g, true);
            if round > 4 {
                assert_eq!(how, Some(How::Reuse), "round {round} buffer {id}");
                assert!(mine[&id].contains(&p));
            } else {
                mine.entry(id).or_default().push(p);
            }
            buf.unmap(&mut pool, &mut g);
            g.draw(id, LEN);
        }
        g.submit();
        g.complete(g.fence.saturating_sub(1));
    }
    g.complete_all();
}

#[test]
fn a_new_buffer_takes_a_finished_region_of_its_class() {
    let (mut pool, mut g) = (Pool::default(), Fake::new());
    let mut a = PoolBuf::new(&mut pool, 1, LEN);
    for _ in 0..3 {
        map(&mut a, &mut pool, &mut g, true);
        a.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    g.submit();
    g.complete_all();
    let made = allocs(&g);
    // same class, smaller buffer
    let mut b = PoolBuf::new(&mut pool, 2, LEN - 100);
    let (_, how) = map(&mut b, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::Take));
    assert_eq!(allocs(&g), made);
    // another class: a new region
    let mut c = PoolBuf::new(&mut pool, 3, 4 * LEN);
    let (_, how) = map(&mut c, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::Grow));
}

#[test]
fn at_the_budget_unsubmitted_work_is_submitted_not_waited_for() {
    // budget: the buffer's 8 regions plus 4 shared
    let mut pool = Pool::with_limits(4 * LEN, usize::MAX);
    let mut g = Fake::new();
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    let mut hows = Vec::new();
    for _ in 0..12 {
        let (_, how) = map(&mut b, &mut pool, &mut g, true);
        hows.push(how.unwrap());
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    assert!(hows.iter().all(|h| *h == How::Grow), "{hows:?}");
    assert_eq!(pool.bytes(), pool.budget());
    // every region pinned by work not submitted: submit and overdraw, no wait
    let (_, how) = map(&mut b, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::SubmitGrow));
    assert_eq!(g.submits, 1);
    assert!(g.waits.is_empty());
    assert_eq!(pool.totals.pass_splits, 1, "the draw's pass was open");
    b.unmap(&mut pool, &mut g);
    g.draw(1, LEN);
    // the overdraft (an eighth of 12 regions) is spent: wait, for a submitted fence only
    let (_, how) = map(&mut b, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::Wait(WaitWhy::Budget)));
    assert_eq!(g.waits.len(), 1);
    assert!(g.waits[0] <= g.fence);
    assert_eq!(g.submits, 1, "the wait did not need a flush");
    b.unmap(&mut pool, &mut g);
    g.submit();
    g.complete_all();
}

#[test]
fn every_buffer_keeps_mains_floor_whatever_the_others_hold() {
    // no shared headroom: buffer 1 fills its 8; buffer 2 still gets 8 without waiting
    let mut pool = Pool::with_limits(0, usize::MAX);
    let mut g = Fake::new();
    let mut a = PoolBuf::new(&mut pool, 1, LEN);
    let mut b = PoolBuf::new(&mut pool, 2, LEN);
    for _ in 0..8 {
        let (_, how) = map(&mut a, &mut pool, &mut g, true);
        assert_eq!(how, Some(How::Grow));
        a.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    for _ in 0..8 {
        let (_, how) = map(&mut b, &mut pool, &mut g, true);
        assert_eq!(how, Some(How::Grow));
        b.unmap(&mut pool, &mut g);
        g.draw(2, LEN);
    }
    assert!(g.waits.is_empty());
    g.submit();
    g.complete_all();
}

#[test]
fn released_bytes_are_throttled_by_submissions() {
    let mut pool = Pool::with_limits(1 << 30, 4 * LEN);
    let mut g = Fake::new();
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    map(&mut b, &mut pool, &mut g, true);
    b.unmap(&mut pool, &mut g);
    for _ in 0..4 {
        g.draw(1, LEN);
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
    }
    assert_eq!(g.submits, 1, "4 regions released in one submission");
    assert_eq!(pool.totals.throttle_submits, 1);
    assert_eq!(
        pool.totals.pass_splits, 1,
        "a draw's pass was open at the throttle"
    );
    // a Present in between resets the count
    for _ in 0..3 {
        g.draw(1, LEN);
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
    }
    g.submit();
    for _ in 0..3 {
        g.draw(1, LEN);
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
    }
    assert_eq!(g.submits, 2, "only the Present");
    assert!(g.waits.is_empty());
    g.complete_all();
}

#[test]
fn destroyed_buffers_return_regions_and_trim_frees_beyond_the_budget() {
    let mut pool = Pool::with_limits(0, usize::MAX);
    let mut g = Fake::new();
    let mut a = PoolBuf::new(&mut pool, 1, LEN);
    for _ in 0..9 {
        map(&mut a, &mut pool, &mut g, true);
        a.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    assert_eq!(pool.bytes(), 9 * LEN, "8 plus one submit-and-overdraw");
    // destroyed between a Map and its Unmap
    map(&mut a, &mut pool, &mut g, true);
    g.destroy(1);
    a.retire(&mut pool, &mut g);
    assert_eq!(pool.budget(), 0);
    // over the budget now: the regions the GPU finished are freed at once, the rest stay
    let evicted = pool.totals.evicted;
    assert!(evicted > 0);
    assert!(pool.bytes() > 0, "regions still read are kept");
    g.submit();
    g.complete_all();
    // a new buffer of the class takes a kept region instead of a new one
    let made = allocs(&g);
    let mut d = PoolBuf::new(&mut pool, 2, LEN);
    let (_, how) = map(&mut d, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::Take));
    assert_eq!(allocs(&g), made);
    assert!(pool.bytes() <= pool.budget());
    d.unmap(&mut pool, &mut g);
    g.submit();
    g.complete_all();
}

#[test]
fn a_freed_address_never_returns_to_its_live_owner_through_a_stale_wrap() {
    let mut pool = Pool::with_limits(0, usize::MAX);
    let mut g = Fake::new();
    let mut a = PoolBuf::new(&mut pool, 1, LEN);
    let (x, _) = map(&mut a, &mut pool, &mut g, true);
    a.unmap(&mut pool, &mut g);
    g.draw(1, LEN);
    for _ in 0..8 {
        map(&mut a, &mut pool, &mut g, true);
        a.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    assert_eq!(pool.bytes(), 9 * LEN);
    g.submit();
    g.complete_all();
    // over the budget: the oldest region, x, is freed while buffer 1 lives
    let (_, how) = map(&mut a, &mut pool, &mut g, true);
    assert_eq!(how, Some(How::Reuse));
    assert_eq!(pool.totals.evicted, 1);
    assert_eq!(pool.ghosts.get(&(x as u64)), Some(&1));
    a.unmap(&mut pool, &mut g);
    g.draw(1, LEN);
    g.submit();
    g.complete_all();
    // buffer 1 discards until the pool grows for it: the arena gives x back first, which
    // must not reach buffer 1 (the executor still caches its old wrap there)
    let mut grew = false;
    for _ in 0..20 {
        let (p, how) = map(&mut a, &mut pool, &mut g, true);
        assert_ne!(p, x);
        a.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
        if how == Some(How::SubmitGrow) {
            grew = true;
            break;
        }
    }
    assert!(grew);
    // a region at x was made and kept from buffer 1 (it may be freed again since: the
    // overdraft puts the pool over its budget, and the ghost comes back with it)
    assert!(pool.totals.avoided >= 1);
    // another buffer may take x and re-point the executor's entry
    let mut c = PoolBuf::new(&mut pool, 3, LEN);
    map(&mut c, &mut pool, &mut g, true);
    c.unmap(&mut pool, &mut g);
    g.draw(3, LEN);
    g.submit();
    g.complete_all();
    // from here x may serve buffer 1 again; the fake's executor asserts no stale wrap
    for _ in 0..32 {
        map(&mut a, &mut pool, &mut g, true);
        a.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
        g.submit();
        g.complete_all();
    }
}

#[test]
fn stats_lines_name_sizes_rates_and_reasons() {
    let l = stats::lines_for_test(10);
    assert!(
        l[0].starts_with("dynmap 1.0s 10 frames: 40 discards (4.0/frame), 8 waits 0.40 ms/frame")
    );
    assert!(
        l[0].contains("[submitted 0, unsubmitted 8, budget 0]"),
        "{}",
        l[0]
    );
    assert!(
        l[0].contains("throttle submits 1; render-pass splits 5 (0.50/frame)"),
        "{}",
        l[0]
    );
    assert!(
        l[1].contains("buf 7 64 KiB: 4.0 discards/frame, 0.8 waits/frame"),
        "{}",
        l[1]
    );
    let l = stats::lines_for_test(0);
    assert!(l[0].contains("(40.0/s)"), "{}", l[0]);
}

/// Threads mapping, writing, drawing and dropping buffers on one device (one lock, as the
/// recorder's), with a GPU thread completing fences: no region changes while the GPU may
/// read it, no stale wrap, nothing freed early.
#[test]
fn stress_threads_and_a_gpu_never_share_a_live_region() {
    struct Dev {
        g: Fake,
        pool: Pool,
    }
    let dev = Arc::new(Mutex::new(Dev {
        g: Fake::new(),
        pool: Pool::with_limits(48 * LEN, 32 * LEN),
    }));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gpu = {
        let (dev, stop) = (dev.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                {
                    let mut d = dev.lock().unwrap();
                    let next = d.g.done + 1;
                    d.g.complete(next);
                }
                std::thread::yield_now();
            }
        })
    };
    let workers: Vec<_> = (0..4u32)
        .map(|t| {
            let dev = dev.clone();
            std::thread::spawn(move || {
                let mut seed = 0x9e37_79b9u32.wrapping_mul(t + 1);
                let mut rnd = move || {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed
                };
                let lens = [16 * K, 40 * K, LEN, 200 * K];
                let mut next_id = 1000 * (t + 1);
                let mut bufs: Vec<(u32, usize, PoolBuf)> = Vec::new();
                for i in 0..3000u32 {
                    let mut d = dev.lock().unwrap();
                    let Dev { g, pool } = &mut *d;
                    if bufs.len() < 3 || rnd() % 50 == 0 {
                        next_id += 1;
                        let len = lens[rnd() as usize % lens.len()];
                        bufs.push((next_id, len, PoolBuf::new(pool, next_id, len)));
                    }
                    let k = rnd() as usize % bufs.len();
                    if bufs.len() > 3 && rnd() % 40 == 0 {
                        let (id, _, mut b) = bufs.swap_remove(k);
                        g.destroy(id);
                        b.retire(pool, g);
                        continue;
                    }
                    let (id, len, b) = &mut bufs[k];
                    let discard = !b.started() || rnd() % 4 != 0;
                    let (p, _) = map(b, pool, g, discard);
                    if discard {
                        write(p, *len, (i ^ t) as u8);
                    }
                    // a draw between Map and Unmap reads the region the buffer is leaving
                    if rnd() % 8 == 0 {
                        g.draw(*id, *len);
                    }
                    if bufs.len() > 3 && rnd() % 64 == 0 {
                        let (id, _, mut b) = bufs.swap_remove(k);
                        g.destroy(id);
                        b.retire(pool, g);
                        continue;
                    }
                    let (id, len, b) = &mut bufs[k];
                    b.unmap(pool, g);
                    g.draw(*id, *len);
                    if rnd() % 16 == 0 {
                        g.submit();
                    }
                }
                let mut d = dev.lock().unwrap();
                let Dev { g, pool } = &mut *d;
                for (id, _, mut b) in bufs {
                    g.destroy(id);
                    b.retire(pool, g);
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    gpu.join().unwrap();
    let mut d = dev.lock().unwrap();
    d.g.submit();
    d.g.complete_all();
    assert!(d.g.reads.is_empty());
    let t = d.pool.totals;
    assert!(t.reuse > 0 && t.take > 0 && t.evicted > 0, "{t:?}");
    let left = d.pool.drain();
    assert_eq!(d.pool.bytes(), 0);
    let arena = d.g.arena.clone();
    for m in left {
        arena.lock().unwrap().free(m);
    }
}

#[test]
fn a_budget_wait_that_times_out_makes_new_regions_and_logs_once() {
    let mut pool = Pool::with_limits(0, usize::MAX);
    let mut g = Fake::new();
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    for _ in 0..10 {
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    g.lost = true;
    let mut seen = std::collections::HashSet::new();
    for k in 0..20u8 {
        let (p, how) = map(&mut b, &mut pool, &mut g, true);
        assert!(
            seen.insert(p as usize),
            "map {k}: a region queued draws still read was handed out again ({how:?})"
        );
        write(p, LEN, k + 1);
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    assert!(pool.timed_out);
    g.lost = false;
    g.submit();
    g.complete_all();
}

#[test]
fn destroying_a_buffer_drops_only_its_own_ghosts() {
    let mut pool = Pool::with_limits(0, usize::MAX);
    let mut g = Fake::new();
    let mut a = PoolBuf::new(&mut pool, 1, LEN);
    let _b = PoolBuf::new(&mut pool, 2, LEN);
    pool.ghosts.insert(0x10000, 1);
    pool.ghosts_of.entry(1).or_default().push(0x10000);
    pool.ghosts.insert(0x20000, 2);
    pool.ghosts_of.entry(2).or_default().push(0x20000);
    a.retire(&mut pool, &mut g);
    assert_eq!(pool.ghosts.get(&0x20000), Some(&2));
    assert!(!pool.ghosts.contains_key(&0x10000));
    assert!(!pool.ghosts_of.contains_key(&1));
}

#[test]
fn huge_lengths_saturate_instead_of_wrapping() {
    let c = class_of(usize::MAX - 3);
    assert!(c >= usize::MAX - PAGE);
    assert_eq!(c % PAGE, 0);
    let mut pool = Pool::with_limits(0, usize::MAX);
    let mut g = Fake::new();
    pool.add_buffer(1, usize::MAX - 3);
    pool.add_buffer(2, usize::MAX - 3);
    assert_eq!(pool.budget(), usize::MAX);
    // no allocation can hold it: the map fails instead of overflowing the accounting
    let mut b = PoolBuf::new(&mut pool, 3, usize::MAX - 3);
    let arena = g.arena.clone();
    let r = b.map(&mut pool, &mut g, true, &[], &mut |len| {
        (len < 1 << 30)
            .then(|| arena.lock().unwrap().alloc(len))
            .flatten()
    });
    assert!(r.is_none());
}

#[test]
fn budget_waits_that_time_out_on_a_broken_stream_do_not_grow_the_pool() {
    let mut pool = Pool::with_limits(0, usize::MAX);
    let mut g = Fake::new();
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    for _ in 0..10 {
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    g.lost = true;
    g.broken = true;
    let before = allocs(&g);
    for _ in 0..300 {
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    assert!(
        allocs(&g) <= before + 2,
        "{} -> {} regions",
        before,
        allocs(&g)
    );
}

#[test]
fn a_successful_budget_wait_resets_the_timeout_growth() {
    let mut pool = Pool::with_limits(0, usize::MAX);
    let mut g = Fake::new();
    let mut b = PoolBuf::new(&mut pool, 1, LEN);
    for _ in 0..10 {
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    g.lost = true;
    for _ in 0..20 {
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
    }
    assert!(pool.timeout_grows.0 > 0, "regions were made after timeouts");
    g.lost = false;
    for _ in 0..40 {
        map(&mut b, &mut pool, &mut g, true);
        b.unmap(&mut pool, &mut g);
        g.draw(1, LEN);
        if pool.timeout_grows == (0, 0) {
            return;
        }
    }
    panic!("the count never came back: {:?}", pool.timeout_grows);
}
