// Multithread stress: random alloc/free/realloc with cross-thread frees and content checks on one
// shared heap, heap destroy racing thread exits (the pin protocol), HeapLock + walk under load.
// VMMATE_HEAP_STRESS_SECS scales the run (default 2 s per test).

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use vmmate_heap::heap;
use vmmate_heap::walk::{self, Entry, Region};
use vmmate_heap::*;

fn secs() -> Duration {
    Duration::from_secs_f64(
        std::env::var("VMMATE_HEAP_STRESS_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2.0),
    )
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn size(&mut self) -> usize {
        match self.below(1000) {
            0..=699 => self.below(129) as usize,
            700..=899 => self.below(2049) as usize,
            900..=979 => self.below(16385) as usize,
            980..=997 => 16385 + self.below(200_000) as usize,
            _ => 0x100000 + self.below(0x80000) as usize,
        }
    }
}

#[derive(Clone, Copy)]
struct Blk {
    p: usize,
    n: usize,
    tag: u8,
}

fn stamp(b: Blk) {
    let p = b.p as *mut u8;
    // SAFETY: the block has b.n bytes.
    unsafe {
        for i in (0..b.n).step_by(61) {
            *p.add(i) = b.tag.wrapping_add(i as u8);
        }
        if b.n > 0 {
            *p.add(b.n - 1) = b.tag ^ 0xff;
        }
    }
}

fn intact(b: Blk) -> bool {
    let p = b.p as *const u8;
    // SAFETY: as above.
    unsafe {
        (0..b.n)
            .step_by(61)
            .all(|i| *p.add(i) == b.tag.wrapping_add(i as u8) || i == b.n - 1)
            && (b.n == 0 || *p.add(b.n - 1) == b.tag ^ 0xff)
    }
}

fn run_mixed(h: usize, threads: usize, seed: u64) {
    let pool: Arc<Mutex<Vec<Blk>>> = Arc::new(Mutex::new(vec![]));
    let stop = Arc::new(AtomicBool::new(false));
    let ops = Arc::new(AtomicUsize::new(0));
    let start = Barrier::new(threads + 1);
    let start = Arc::new(start);
    let hs: Vec<_> = (0..threads)
        .map(|t| {
            let (pool, stop, ops, start) = (pool.clone(), stop.clone(), ops.clone(), start.clone());
            std::thread::spawn(move || {
                let hp = h as *mut u8;
                let mut r = Rng((seed ^ (t as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1);
                let mut mine: Vec<Blk> = vec![];
                start.wait();
                let mut n = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    match r.below(100) {
                        0..=44 => {
                            let size = r.size();
                            let f = if r.below(8) == 0 { HEAP_ZERO_MEMORY } else { 0 };
                            let p = heap::alloc(hp, f, size).expect("alloc") as usize;
                            if f != 0 {
                                let zeroed = (0..size).step_by(97).all(|i| {
                                    // SAFETY: size bytes.
                                    unsafe { *((p + i) as *const u8) == 0 }
                                });
                                assert!(zeroed, "zeroed");
                            }
                            assert_eq!(heap::size(hp, 0, p as *const u8), Ok(size));
                            let b = Blk {
                                p,
                                n: size,
                                tag: r.next() as u8,
                            };
                            stamp(b);
                            if r.below(4) == 0 {
                                pool.lock().unwrap().push(b);
                            } else {
                                mine.push(b);
                            }
                        }
                        45..=79 if !mine.is_empty() => {
                            let i = r.below(mine.len() as u64) as usize;
                            let b = mine.swap_remove(i);
                            assert!(intact(b), "block {:#x} size {} corrupted", b.p, b.n);
                            assert_eq!(heap::free(hp, 0, b.p as *mut u8), STATUS_SUCCESS);
                        }
                        80..=89 => {
                            let b = pool.lock().unwrap().pop();
                            if let Some(b) = b {
                                assert!(intact(b), "pooled block corrupted");
                                assert_eq!(heap::free(hp, 0, b.p as *mut u8), STATUS_SUCCESS);
                            }
                        }
                        90..=99 if !mine.is_empty() => {
                            let i = r.below(mine.len() as u64) as usize;
                            let b = mine[i];
                            assert!(intact(b));
                            let size = r.size();
                            let q = realloc(hp, 0, b.p as *mut u8, size).expect("realloc") as usize;
                            let keep = Blk {
                                p: q,
                                n: b.n.min(size),
                                tag: b.tag,
                            };
                            if b.n <= size {
                                assert!(intact(keep), "realloc lost data");
                            }
                            let nb = Blk {
                                p: q,
                                n: size,
                                tag: r.next() as u8,
                            };
                            stamp(nb);
                            mine[i] = nb;
                        }
                        _ => {}
                    }
                }
                for b in mine {
                    assert!(intact(b));
                    heap::free(hp, 0, b.p as *mut u8);
                }
                ops.fetch_add(n, Ordering::Relaxed);
            })
        })
        .collect();
    start.wait();
    std::thread::sleep(secs());
    stop.store(true, Ordering::Relaxed);
    for t in hs {
        t.join().unwrap();
    }
    for b in pool.lock().unwrap().drain(..) {
        assert!(intact(b));
        heap::free(h as *mut u8, 0, b.p as *mut u8);
    }
    assert_eq!(walk::check(h as *mut u8), Ok(()));
    eprintln!("{} ops over {threads} threads", ops.load(Ordering::Relaxed));
}

#[test]
fn mixed_ops_on_a_private_heap() {
    common::init();
    let h = heap::create(0, std::ptr::null_mut(), 0, 0, 0) as usize;
    run_mixed(h, 8, 1);
    let busy = busy_entries(h as *mut u8);
    assert_eq!(busy, 0, "every block freed");
    assert!(heap::destroy(h as *mut u8).is_null());
}

#[test]
fn mixed_ops_on_the_process_heap_with_debug_checks() {
    common::init();
    let h = heap::create(
        0,
        std::ptr::null_mut(),
        0,
        0,
        FLG_HEAP_ENABLE_TAIL_CHECK | FLG_HEAP_ENABLE_FREE_CHECK,
    ) as usize;
    run_mixed(h, 4, 2);
    heap::destroy(h as *mut u8);
    run_mixed(common::init() as usize, 4, 3);
}

fn entry() -> Entry {
    Entry {
        data: std::ptr::null_mut(),
        size: 0,
        overhead: 0,
        region_index: 0,
        flags: 0,
        region: Region {
            committed: 0,
            uncommitted: 0,
            first: std::ptr::null_mut(),
            last: std::ptr::null_mut(),
        },
    }
}

fn busy_entries(h: *mut u8) -> usize {
    let mut e = entry();
    let mut n = 0;
    while walk_(h, &mut e) == STATUS_SUCCESS {
        if e.flags & walk::ENTRY_BUSY != 0 {
            n += 1;
        }
    }
    n
}

#[test]
fn destroy_races_thread_exits() {
    common::init();
    let deadline = Instant::now() + secs();
    let mut rounds = 0;
    while Instant::now() < deadline || rounds < 20 {
        rounds += 1;
        let h = heap::create(0, std::ptr::null_mut(), 0, 0, 0) as usize;
        let done = Arc::new(Barrier::new(5));
        let ts: Vec<_> = (0..4)
            .map(|t| {
                let done = done.clone();
                std::thread::spawn(move || {
                    let hp = h as *mut u8;
                    let mut r = Rng(rounds as u64 * 31 + t);
                    let v: Vec<_> = (0..200)
                        .map(|_| heap::alloc(hp, 0, r.below(300) as usize).unwrap())
                        .collect();
                    for p in v {
                        heap::free(hp, 0, p);
                    }
                    // done with h; this thread's cache still holds h's blocks while it exits
                    done.wait();
                    for _ in 0..r.below(3000) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        done.wait();
        assert!(heap::destroy(h as *mut u8).is_null());
        for t in ts {
            t.join().unwrap();
        }
    }
    eprintln!("{rounds} rounds");
}

#[test]
fn walk_under_lock_while_others_allocate() {
    common::init();
    let h = heap::create(0, std::ptr::null_mut(), 0, 0, 0) as usize;
    let stop = Arc::new(AtomicBool::new(false));
    let ws: Vec<_> = (0..3)
        .map(|t| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let hp = h as *mut u8;
                let mut r = Rng(77 + t);
                let mut v = vec![];
                while !stop.load(Ordering::Relaxed) {
                    if v.len() < 500 && r.below(2) == 0 {
                        v.push(heap::alloc(hp, 0, r.size().min(50_000)).unwrap());
                    } else if let Some(p) = v.pop() {
                        heap::free(hp, 0, p);
                    }
                }
                for p in v {
                    heap::free(hp, 0, p);
                }
            })
        })
        .collect();
    let deadline = Instant::now() + secs();
    let mut walks = 0;
    while Instant::now() < deadline {
        assert!(heap::lock(h as *mut u8));
        let mut e = entry();
        let mut n = 0;
        loop {
            match walk_(h as *mut u8, &mut e) {
                STATUS_SUCCESS => n += 1,
                STATUS_NO_MORE_ENTRIES => break,
                s => panic!("walk {s:#x}"),
            }
            assert!(n < 10_000_000);
        }
        assert!(heap::unlock(h as *mut u8));
        walks += 1;
    }
    stop.store(true, Ordering::Relaxed);
    for w in ws {
        w.join().unwrap();
    }
    assert_eq!(walk::check(h as *mut u8), Ok(()));
    heap::destroy(h as *mut u8);
    eprintln!("{walks} walks");
}

#[allow(dead_code, reason = "a subset per test file")]
fn realloc(h: *mut u8, f: u32, p: *mut u8, n: usize) -> Result<*mut u8, u32> {
    // SAFETY: the tests own their blocks.
    unsafe { vmmate_heap::heap::realloc(h, f, p, n) }
}

#[allow(dead_code, reason = "a subset per test file")]
fn query_info(h: *mut u8, c: u32, info: *mut u8, n: usize, out: *mut usize) -> u32 {
    // SAFETY: test buffers.
    unsafe { vmmate_heap::heap::query_info(h, c, info, n, out) }
}

#[allow(dead_code, reason = "a subset per test file")]
fn set_info(h: *mut u8, c: u32, info: *const u8, n: usize) -> u32 {
    // SAFETY: test buffers.
    unsafe { vmmate_heap::heap::set_info(h, c, info, n) }
}

#[allow(dead_code, reason = "a subset per test file")]
fn walk_(h: *mut u8, e: *mut vmmate_heap::walk::Entry) -> u32 {
    // SAFETY: a test entry.
    unsafe { vmmate_heap::walk::walk(h, e) }
}
