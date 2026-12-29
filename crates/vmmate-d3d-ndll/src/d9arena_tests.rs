//! D9N W3a: the arena's tail protocol (Need -> HOST ALLOC -> re-issue), the FREE drain, zeroed
//! reuse (row 439 N3), and a differential of the D3D9 core on the arena against host memory.
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex, MutexGuard};

use vmmate_gpucmd::{Any, Consumer};

use super::*;
use crate::calltls::CallTls;
use crate::ctx::call::set_host_answer_for_tests;
use crate::d3d9::core::{
    Buffer9, Graveyard, Image, ImageDesc, ImageKind, create_buffer, create_image,
};
use crate::guest::Arena;
use crate::guestheap::{BIG, CHUNK};
use crate::recorder::Recorder;
use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::resource::{pool, usage};

const E_OUTOFMEMORY: u32 = 0x8007_000e;
/// The fake guest space: guest addresses FAKE.. live in one host allocation.
const FAKE: u32 = 0x1000_0000;
const SPACE: u32 = 512 << 20;
static NEXT: AtomicU32 = AtomicU32::new(FAKE);

/// Serializes the tests (one process-wide heap), empties the heap, maps the fake space and
/// installs the hooks.
fn setup() -> MutexGuard<'static, ()> {
    let g = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    static MAP: std::sync::Once = std::sync::Once::new();
    MAP.call_once(|| {
        let layout = std::alloc::Layout::from_size_align(SPACE as usize, 64 << 10).unwrap();
        // SAFETY: nonzero size; kept for the whole test process.
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!p.is_null());
        HOST_DELTA.store((p as usize).wrapping_sub(FAKE as usize), Ordering::Relaxed);
        let _ = STORE_ALLOC.set(store_alloc);
        let _ = crate::d3d9::core::DYN_ALLOC.set(dyn_alloc);
    });
    *heap() = GuestHeap::default();
    owed().clear();
    g
}

/// Fake regions handed out: (base, length, given back).
static GIVEN: Mutex<Vec<(u32, u32, bool)>> = Mutex::new(Vec::new());

/// The wait stub's VirtualAlloc: zero fake guest memory, a released region of the same size again
/// (the heap's releases stand for the wake stub's VirtualFree), else fresh space.
fn valloc(bytes: u32) -> u32 {
    let mut given = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    for r in heap().take_releases() {
        if let Some(g) = given.iter_mut().find(|g| g.0 == r) {
            g.2 = true;
        }
    }
    if let Some(g) = given.iter_mut().find(|g| g.2 && g.1 == bytes) {
        g.2 = false;
        // SAFETY: a fake region of bytes bytes inside the test's host allocation, freed by the heap.
        unsafe { std::ptr::write_bytes(host(g.0), 0, bytes as usize) };
        return g.0;
    }
    let base = NEXT.fetch_add(bytes, Ordering::Relaxed);
    assert!(base - FAKE + bytes <= SPACE, "fake guest space exhausted");
    given.push((base, bytes, false));
    base
}

/// One call as the engine runs it: tail, answer (answer(bytes) gives the base), re-issue, until it
/// completes. The result and the number of HOST ALLOC tails.
fn issue(
    block: u32,
    guest: &Arena,
    mut answer: impl FnMut(u32) -> u32,
    mut f: impl FnMut() -> Res,
) -> (Res, u32) {
    let mut tails = 0;
    loop {
        let r = run(guest, block, &mut f);
        CallTls::here().host_answer.set(None);
        match r {
            Err(Stop::Host { hwnd, query }) if query == host_query::ALLOC => {
                tails += 1;
                assert!(tails < 64, "a call that never completes");
                set_host_answer_for_tests(host_query::ALLOC, answer(hwnd));
            }
            r => return (r, tails),
        }
    }
}

fn guest() -> Arena {
    guest_at(0x0010_0000)
}

/// A second device's d9 block.
fn guest_at(base: u32) -> Arena {
    Arena::new(base, d9::BLOCK_LEN as usize)
}

#[test]
fn a_need_tails_host_alloc_and_the_reissue_serves_the_parked_block() {
    let _s = setup();
    let g = guest();
    let mut kept = Vec::new();
    let mut base = 0;
    let (r, tails) = issue(
        0,
        &g,
        |bytes| {
            assert_eq!(bytes, CHUNK);
            base = valloc(bytes);
            base
        },
        || match store_alloc(100) {
            Some(m) => {
                kept.push(m);
                Ok(0)
            }
            None => Ok(E_OUTOFMEMORY),
        },
    );
    assert_eq!((r, tails), (Ok(0), 1));
    assert_eq!(kept[0].bytes().as_ptr(), host(base).cast_const());
    let s = stats();
    assert_eq!((s.committed, s.grows), (u64::from(CHUNK), 1));
    drop(kept);
    assert_eq!(stats().in_use, 0);
}

#[test]
fn a_failed_answer_lets_the_core_answer_out_of_memory() {
    let _s = setup();
    let g = guest();
    let mut f = || match store_alloc(100) {
        Some(_) => Ok(0),
        None => Ok(E_OUTOFMEMORY),
    };
    assert_eq!(issue(0, &g, |_| 0, &mut f), (Ok(E_OUTOFMEMORY), 1));
    // the next call asks again
    let mut served = 0;
    assert_eq!(
        issue(
            0,
            &g,
            |b| {
                served += 1;
                valloc(b)
            },
            &mut f
        ),
        (Ok(0), 1)
    );
    assert_eq!(served, 1);
}

#[test]
fn an_unused_park_goes_back_to_the_heap() {
    let _s = setup();
    let g = guest();
    let mut first = true;
    let (r, tails) = issue(0, &g, valloc, || {
        if std::mem::take(&mut first) {
            let _ = store_alloc(4096);
            Ok(E_OUTOFMEMORY)
        } else {
            Ok(0)
        }
    });
    assert_eq!((r, tails), (Ok(0), 1));
    let s = stats();
    assert_eq!((s.in_use, s.committed), (0, u64::from(CHUNK)));
}

#[test]
fn a_call_that_succeeded_without_memory_asks_at_the_next_call() {
    let _s = setup();
    let g = guest();
    assert_eq!(
        issue(0, &g, valloc, || {
            let _ = dyn_alloc(64 << 10);
            Ok(0)
        }),
        (Ok(0), 0)
    );
    let mut ran = 0;
    assert_eq!(
        issue(0, &g, valloc, || {
            ran += 1;
            Ok(7)
        }),
        (Ok(7), 1)
    );
    assert_eq!(ran, 1, "the owed ask comes before the call runs");
    let s = stats();
    assert_eq!((s.in_use, s.grows), (0, 1));
    let (r, tails) = issue(0, &g, valloc, || {
        Ok(u32::from(dyn_alloc(64 << 10).is_none()))
    });
    assert_eq!((r, tails), (Ok(0), 0), "the region arrived");
}

#[test]
fn big_requests_get_their_own_region_and_go_back_as_free_entries() {
    let _s = setup();
    let g = guest();
    let block = g.base;
    let mut base = 0;
    let mut kept = None;
    let (r, tails) = issue(
        block,
        &g,
        |b| {
            assert_eq!(b, 2 << 20);
            base = valloc(b);
            base
        },
        || match dyn_alloc(2 << 20) {
            Some(m) => {
                kept = Some(m);
                Ok(0)
            }
            None => Ok(E_OUTOFMEMORY),
        },
    );
    assert_eq!((r, tails), (Ok(0), 1));
    assert_eq!(kept.as_ref().unwrap().as_ptr(), host(base));
    assert_eq!(take_teardown(true), None);
    drop(kept);
    assert_eq!(issue(block, &g, valloc, || Ok(0)), (Ok(0), 0));
    let q = block + d9::TEARDOWN;
    assert_eq!(g.read_u32(q), Ok(1));
    assert_eq!(g.read_u32(q + 8), Ok(d9::teardown::FREE));
    assert_eq!(g.read_u32(q + 12), Ok(base));
    assert_eq!(take_teardown(true), Some(block));
    assert_eq!(take_teardown(true), None);
}

/// A wake owed to device A (its call ended with a kick) is dropped for every
/// thread by A's final Release on another thread, so no later call names A's freed block.
#[test]
fn an_owed_wake_dies_with_its_block_on_every_thread() {
    let _s = setup();
    let a = guest();
    let c = guest_at(0x0020_0000);
    heap().give_back(0x7100_0000);
    assert_eq!(issue(a.base, &a, valloc, || Ok(0)), (Ok(0), 0));
    assert_eq!(a.read_u32(a.base + d9::TEARDOWN), Ok(1));
    // the Present's call ended with its deferred kick: the TEARDOWN stays owed
    assert_eq!(take_teardown(false), None);
    assert_eq!(
        take_teardown(true),
        None,
        "the call's device does not outlive the call"
    );
    let ab = a.base;
    std::thread::spawn(move || forget_block(ab)).join().unwrap();
    assert_eq!(issue(a.base, &a, valloc, || Ok(0)), (Ok(0), 0));
    assert_eq!(take_teardown(true), None);
    assert_eq!(issue(c.base, &c, valloc, || Ok(0)), (Ok(0), 0));
    assert_eq!(take_teardown(true), None);
}

/// Owed wakes are per device and process-wide: a second device's drain
/// does not overwrite the first's, and the next call on a device takes its wake from any thread.
#[test]
fn an_owed_wake_goes_with_the_next_call_on_its_device_from_any_thread() {
    let _s = setup();
    let a = guest();
    let b = guest_at(0x0020_0000);
    heap().give_back(0x7200_0000);
    assert_eq!(issue(a.base, &a, valloc, || Ok(0)), (Ok(0), 0));
    assert_eq!(take_teardown(false), None);
    heap().give_back(0x7300_0000);
    assert_eq!(issue(b.base, &b, valloc, || Ok(0)), (Ok(0), 0));
    assert_eq!(take_teardown(false), None);
    let (ab, bb) = (a.base, b.base);
    let got = std::thread::spawn(move || {
        // the same devices' blocks as another thread's calls see them (nothing queued since)
        let (ga, gb) = (guest(), guest_at(bb));
        let x = (issue(ab, &ga, valloc, || Ok(0)), take_teardown(true));
        let y = (issue(bb, &gb, valloc, || Ok(0)), take_teardown(true));
        (x, y)
    })
    .join()
    .unwrap();
    assert_eq!(got, (((Ok(0), 0), Some(ab)), ((Ok(0), 0), Some(bb))));
    assert_eq!(b.read_u32(b.base + d9::TEARDOWN + 12), Ok(0x7300_0000));
    assert!(owed().is_empty());
}

#[test]
fn a_full_queue_keeps_the_release_owed() {
    let _s = setup();
    let g = guest();
    let q = g.base + d9::TEARDOWN;
    g.write_u32(q, d9::TEARDOWN_SLOTS + 5).unwrap();
    g.write_u32(q + 4, 5).unwrap();
    heap().give_back(0x7000_0000);
    assert_eq!(issue(g.base, &g, valloc, || Ok(0)), (Ok(0), 0));
    assert!(heap().releases_due());
    assert_eq!(take_teardown(true), None);
    // the stub ran the queue: room again, the owed release goes out (wrapping index)
    g.write_u32(q + 4, d9::TEARDOWN_SLOTS + 5).unwrap();
    assert_eq!(issue(g.base, &g, valloc, || Ok(0)), (Ok(0), 0));
    let at = (d9::TEARDOWN_SLOTS + 5) % d9::TEARDOWN_SLOTS;
    assert_eq!(g.read_u32(q + 12 + at * 8), Ok(0x7000_0000));
    assert_eq!(g.read_u32(q), Ok(d9::TEARDOWN_SLOTS + 6));
    assert!(!heap().releases_due());
    let _ = take_teardown(true);
}

#[test]
fn push_free_refuses_a_scribbled_queue_and_wraps_its_counters() {
    let g = guest();
    let q = g.base + d9::TEARDOWN;
    g.write_u32(q, 3).unwrap();
    g.write_u32(q + 4, 9).unwrap();
    assert_eq!(push_free(&g, g.base, &[0x10000]), 0);
    g.write_u32(q, u32::MAX).unwrap();
    g.write_u32(q + 4, u32::MAX - 2).unwrap();
    assert_eq!(push_free(&g, g.base, &[0x10000, 0x20000]), 2);
    assert_eq!(g.read_u32(q), Ok(1));
}

/// Row 439 N3: a reused block reaches the app zeroed; fresh memory is not cleared (it is zero).
#[test]
fn reused_blocks_are_zeroed_before_they_are_handed_out() {
    let _s = setup();
    let g = guest();
    let mut m = None;
    let _ = issue(0, &g, valloc, || {
        m = store_alloc(4096);
        Ok(if m.is_some() { 0 } else { E_OUTOFMEMORY })
    });
    let mut a = m.take().unwrap();
    let p = a.bytes().as_ptr();
    a.bytes_mut().fill(0xab);
    drop(a);
    let mut b = store_alloc(4096).unwrap();
    assert_eq!(b.bytes().as_ptr(), p, "the same block again");
    assert!(b.bytes().iter().all(|&x| x == 0));
    b.bytes_mut()[7] = 1;
    drop(b);
    let d = dyn_alloc(16 << 10).unwrap();
    // SAFETY: 16 KiB of a live mapping.
    let fresh = unsafe { std::slice::from_raw_parts(d.as_ptr(), 16 << 10) };
    assert!(fresh.iter().all(|&x| x == 0));
}

// ------------------------------------------------------------------ differential

type Log = Arc<Mutex<Vec<String>>>;

fn recorder() -> (Recorder, Log) {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let log: Log = Arc::default();
    let l = log.clone();
    r.set_kick(Box::new(move || {
        while let Some(cmd) = c.next_any() {
            let cmd = cmd.expect("valid command");
            let fence = match cmd {
                Any::Core(vmmate_gpucmd::Cmd::Fence { value }) => Some(value),
                _ => None,
            };
            let s = format!("{cmd:?}");
            l.lock().unwrap().push(
                s.split([' ', '{', '('])
                    .take(2)
                    .collect::<Vec<_>>()
                    .join("."),
            );
            if let Some(v) = fence {
                c.signal_fence(v);
            }
        }
    }));
    (r, log)
}

enum Res9 {
    Tex(Box<Image>),
    Buf(Box<Buffer9>),
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }
}

fn hr<T>(r: Result<T, i32>) -> u32 {
    r.map_or_else(|e| e as u32, |_| 0)
}

/// What an app sees of a random run of creates, locks (with what each lock shows before it
/// writes), unlocks and releases of lockable textures, system-memory buffers and dynamic in-place
/// buffers, and the kinds of the commands recorded.
fn arm(seed: u64, on_host: bool, rounds: u32) -> (Vec<String>, Vec<String>, u32) {
    HOST_ARM.set(on_host);
    let g = guest();
    let (mut rec, log) = recorder();
    let grave = Arc::new(Graveyard::default());
    let mut rng = Rng(seed | 1);
    let mut slots: Vec<Option<Res9>> = (0..6).map(|_| None).collect();
    let mut seen = Vec::new();
    let mut tails = 0;
    for round in 0..rounds {
        let i = (rng.next() % 6) as usize;
        let byte = (round % 250) as u8 + 1;
        let op = rng.next() % 8;
        let rec = &mut rec;
        let mut out = String::new();
        let (r, t) = issue(0, &g, valloc, || {
            out.clear();
            match (op, &slots[i]) {
                (0 | 1, _) => {
                    let side = [16, 64, 256, 1024][(rng.0 % 4) as usize];
                    let d = ImageDesc {
                        kind: ImageKind::Texture,
                        d3dfmt: d3dfmt::A8R8G8B8,
                        width: side,
                        height: side,
                        depth: 1,
                        levels: 1 + (rng.0 as u32 >> 3) % 3,
                        usage: 0,
                        pool: if op == 0 {
                            pool::MANAGED
                        } else {
                            pool::SYSTEMMEM
                        },
                        samples: 1,
                        lockable: true,
                    };
                    match create_image(Some(&mut *rec), &grave, d) {
                        Ok(t) => {
                            out = format!("new tex {side}");
                            slots[i] = Some(Res9::Tex(Box::new(t)));
                            Ok(0)
                        }
                        Err(e) => Ok(e as u32),
                    }
                }
                (2, _) => {
                    let size = [4 << 10, 64 << 10, 1 << 20, 3 << 20][(rng.0 % 4) as usize];
                    let (u, p) = if rng.0 & 16 != 0 {
                        (usage::DYNAMIC | usage::WRITEONLY, pool::DEFAULT)
                    } else {
                        (0, pool::SYSTEMMEM)
                    };
                    match create_buffer(Some(&mut *rec), &grave, size, u, p, 0x4, 0) {
                        Ok(b) => {
                            out = format!("new buf {size} {p}");
                            slots[i] = Some(Res9::Buf(Box::new(b)));
                            Ok(0)
                        }
                        Err(e) => Ok(e as u32),
                    }
                }
                (3, _) => {
                    out = "drop".into();
                    slots[i] = None;
                    Ok(0)
                }
                (_, Some(Res9::Tex(t))) => {
                    let sub = (rng.0 as u32 >> 5) % t.subresources();
                    let flags = [0, 0x10, 0x2000][(rng.0 % 3) as usize];
                    match t.lock(Some(&mut *rec), sub, None, flags) {
                        Ok((p, pitch, _)) => {
                            let n = pitch as usize * 4;
                            // SAFETY: the first rows of the locked level (every level is at least
                            // 4 rows of pitch bytes: the smallest level here is 4x4).
                            let v = unsafe { std::slice::from_raw_parts_mut(p, n) };
                            let sum: u64 = v.iter().map(|&x| u64::from(x)).sum();
                            if flags & 0x10 == 0 {
                                v.fill(byte);
                            }
                            out = format!("tex lock {sub} {flags:#x} sum {sum}");
                            Ok(hr(t.unlock(&mut *rec, sub, None)))
                        }
                        Err(e) => Ok(e as u32),
                    }
                }
                (_, Some(Res9::Buf(b))) => {
                    let flags = [0, 0x1000, 0x2000, 0x2000][(rng.0 % 4) as usize];
                    match b.lock(&mut *rec, 0, 0, flags) {
                        Ok(p) => {
                            let n = (b.size as usize).min(4096);
                            // SAFETY: the start of the locked buffer (the lock maps all of it).
                            let v = unsafe { std::slice::from_raw_parts_mut(p, n) };
                            let sum: u64 = v.iter().map(|&x| u64::from(x)).sum();
                            v.fill(byte);
                            out = format!("buf lock {flags:#x} sum {sum}");
                            Ok(hr(b.unlock(&mut *rec)))
                        }
                        Err(e) => Ok(e as u32),
                    }
                }
                (_, None) => Ok(0),
            }
        });
        tails += t;
        seen.push(format!("{round}: {r:?} {out}"));
        if round % 16 == 15 {
            rec.flush();
        }
    }
    drop(slots);
    rec.flush();
    HOST_ARM.set(false);
    let cmds = log.lock().unwrap().clone();
    (seen, cmds, tails)
}

/// The core on the arena (an empty heap, so every region arrives through the tail and re-issue
/// loop, with reused blocks zeroed) shows the app what it shows on host memory, records the same
/// command kinds, and gives every block back.
#[test]
fn the_core_on_the_arena_matches_the_core_on_host_memory() {
    let _s = setup();
    for seed in [1u64, 0x9e37_79b9, 0x5eed_d9a3] {
        *heap() = GuestHeap::default();
        let (host_seen, host_cmds, host_tails) = arm(seed, true, 600);
        let (seen, cmds, tails) = arm(seed, false, 600);
        assert_eq!(host_tails, 0);
        assert!(tails > 0, "the arena grew through the tail");
        for (a, b) in host_seen.iter().zip(&seen) {
            assert_eq!(a, b, "seed {seed:#x}");
        }
        assert_eq!(host_seen.len(), seen.len());
        assert_eq!(host_cmds, cmds, "seed {seed:#x}");
        let s = stats();
        assert_eq!(s.in_use, 0, "seed {seed:#x}: every block came back");
        assert!(s.grows >= u64::from(tails > 0));
        let _ = BIG;
    }
}

#[test]
fn a_reserve_asks_before_the_call_commits_and_the_hook_gets_its_block() {
    let _s = setup();
    let g = guest();
    let mut committed = 0;
    let mut kept = None;
    let (r, tails) = issue(0, &g, valloc, || {
        reserve(100, GRAN)?;
        committed += 1;
        kept = store_alloc(100);
        Ok(if kept.is_some() { 0 } else { E_OUTOFMEMORY })
    });
    assert_eq!((r, tails, committed), (Ok(0), 1, 1));
    assert_eq!(stats().in_use, 112);
}

/// An unused big region a re-issue parked waits for its size: the
/// fallback call after it gets it with no further query.
#[test]
fn an_unused_big_park_waits_for_the_next_request_of_its_size() {
    let _s = setup();
    let g = guest();
    let fallback = || Ok(u32::from(dyn_alloc(2 << 20).is_none()));
    assert_eq!(issue(0, &g, valloc, fallback), (Ok(1), 0));
    assert_eq!(issue(0, &g, valloc, || Ok(0)), (Ok(0), 1));
    let mut kept = None;
    let (r, tails) = issue(0, &g, valloc, || {
        kept = dyn_alloc(2 << 20);
        Ok(u32::from(kept.is_none()))
    });
    assert_eq!((r, tails), (Ok(0), 0));
    assert_eq!(stats().grows, 1);
}

#[test]
fn a_call_takes_at_most_max_rounds_then_answers_out_of_memory() {
    let _s = setup();
    let g = guest();
    let mut n = 0usize;
    let (r, tails) = issue(0, &g, valloc, || {
        n += 1;
        Ok(if dyn_alloc((n + 1) << 20).is_some() {
            0
        } else {
            E_OUTOFMEMORY
        })
    });
    assert_eq!((r, tails), (Ok(E_OUTOFMEMORY), MAX_ROUNDS));
    assert_eq!(
        issue(0, &g, valloc, || Ok(0)),
        (Ok(0), 0),
        "the next call starts afresh"
    );
}

#[test]
fn a_need_outside_a_call_is_not_recorded() {
    let _s = setup();
    let before = outside_refusals();
    assert!(store_alloc(100).is_none());
    assert_eq!(WANT.get(), None);
    assert_eq!(outside_refusals(), before + 1);
}
