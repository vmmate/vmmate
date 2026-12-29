// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Host tests of the message queue. Area-level tests run on private areas; entry-point tests share
//! the process's one object and take [`serial`]. loom_tests.rs model-checks the protocol.

use super::area::NODES;
use super::srv::MsgqSrv;
use super::*;
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const GEN: u16 = 7;
const WM_USER: u32 = 0x400;

struct Boxed(*mut Area);
// SAFETY: Area is designed for sharing between threads.
unsafe impl Send for Boxed {}
// SAFETY: as above.
unsafe impl Sync for Boxed {}
impl Boxed {
    fn new() -> Boxed {
        // SAFETY: a non-zero layout; all-zero is what a fresh shm page holds.
        let a = Boxed(unsafe { alloc_zeroed(Layout::new::<Area>()) } as *mut Area);
        a.get().init(GEN, 100, 0, 0);
        a
    }
    fn get(&self) -> &Area {
        // SAFETY: lives as long as self.
        unsafe { &*self.0 }
    }
    /// The area's raw words, to play a process that scribbles over it.
    #[allow(
        clippy::mut_from_ref,
        reason = "a test plays a process scribbling over shared memory"
    )]
    fn words(&self) -> &mut [u64] {
        // SAFETY: a test's private area, written while no other thread uses it.
        unsafe { std::slice::from_raw_parts_mut(self.0 as *mut u64, AREA_SIZE / 8) }
    }
}
impl Drop for Boxed {
    fn drop(&mut self) {
        // SAFETY: from alloc_zeroed with the same layout.
        unsafe { dealloc(self.0 as *mut u8, Layout::new::<Area>()) };
    }
}

fn m(msg: u32, wparam: u64) -> Msg {
    Msg {
        msg,
        wparam,
        ..Msg::default()
    }
}

fn drain_all(a: &Area, q: &mut Deque) -> Vec<u64> {
    q.drain(a, GEN);
    let mut v = vec![];
    while let Some(x) = q.at(a, 0) {
        v.push(x.wparam);
        q.remove(a, GEN, 0);
    }
    v
}

#[test]
fn the_area_is_one_page_with_the_writers_on_separate_128_byte_lines() {
    use core::mem::{offset_of, size_of};
    assert_eq!(size_of::<Area>(), AREA_SIZE);
    assert_eq!(AREA_SIZE, 16384, "one page on Apple Silicon");
    assert_eq!(NODES, 246);
    let _ = offset_of!(Msg, poster);
    assert!(size_of::<Msg>() <= 64 - 8);
}

#[test]
fn posts_come_out_oldest_first_across_batches() {
    let b = Boxed::new();
    let a = b.get();
    let mut q = Deque::new();
    for i in 0..5 {
        a.post(GEN, &m(WM_USER, i), true).unwrap();
    }
    q.drain(a, GEN);
    for i in 5..8 {
        a.post(GEN, &m(WM_USER, i), true).unwrap();
    }
    assert_eq!(drain_all(a, &mut q), (0..8).collect::<Vec<_>>());
}

#[test]
fn a_message_filtered_out_keeps_its_place() {
    let b = Boxed::new();
    let a = b.get();
    let mut q = Deque::new();
    for i in 0..4 {
        a.post(GEN, &m(WM_USER, i), true).unwrap();
    }
    q.drain(a, GEN);
    q.remove(a, GEN, 2);
    assert_eq!(drain_all(a, &mut q), vec![0, 1, 3]);
}

#[test]
fn a_full_area_refuses_and_retrieving_makes_room() {
    let b = Boxed::new();
    let a = b.get();
    let mut q = Deque::new();
    for i in 0..NODES as u64 {
        a.post(GEN, &m(WM_USER, i), true).unwrap();
    }
    assert_eq!(a.post(GEN, &m(WM_USER, 999), true), Err(Refused::Full));
    q.drain(a, GEN);
    assert_eq!(q.len(), NODES);
    assert_eq!(
        a.post(GEN, &m(WM_USER, 999), true),
        Err(Refused::Full),
        "the deque holds its nodes"
    );
    q.remove(a, GEN, 0);
    a.post(GEN, &m(WM_USER, 999), true).unwrap();
    let v = drain_all(a, &mut q);
    assert_eq!(v.len(), NODES);
    assert_eq!(*v.last().unwrap(), 999);
    assert_eq!(v[0], 1);
}

#[test]
fn server_messages_send_later_posts_behind_them() {
    let b = Boxed::new();
    let a = b.get();
    a.set_srv_posted(1);
    assert_eq!(a.post(GEN, &m(WM_USER, 1), true), Err(Refused::SrvPosted));
    a.set_srv_posted(0);
    a.post(GEN, &m(WM_USER, 1), true).unwrap();
}

#[test]
fn a_stale_generation_can_neither_pop_nor_push() {
    let b = Boxed::new();
    let a = b.get();
    assert_eq!(a.post(GEN - 1, &m(WM_USER, 1), true), Err(Refused::Stale));
    assert_eq!(a.pop_free(GEN + 1), Err(Refused::Stale));
    // popped under the old generation, then the area changes hands: the node never lands
    let held = a.pop_free(GEN).unwrap();
    assert!(!a.freeze_audit(GEN, GEN + 1), "the held node shows");
    a.free_node(GEN, held);
    a.init(GEN + 2, 200, 0, 0);
    assert_eq!(a.post(GEN, &m(WM_USER, 1), true), Err(Refused::Stale));
    a.post(GEN + 2, &m(WM_USER, 1), true).unwrap();
}

#[test]
fn close_refuses_later_posts_and_gives_their_node_back() {
    let b = Boxed::new();
    let a = b.get();
    let mut q = Deque::new();
    a.post(GEN, &m(WM_USER, 1), true).unwrap();
    a.close(GEN);
    assert_eq!(a.post(GEN, &m(WM_USER, 2), true), Err(Refused::Stale));
    assert_eq!(drain_all(a, &mut q), vec![1]);
    assert!(
        a.freeze_audit(GEN, GEN + 1),
        "no node leaked by the refused post"
    );
}

#[test]
fn a_stopped_poster_stalls_nobody() {
    let b = Boxed::new();
    let a = b.get();
    let mut q = Deque::new();
    let stopped = a.pop_free(GEN).unwrap();
    for i in 0..10 {
        a.post(GEN, &m(WM_USER, i), true).unwrap();
    }
    assert_eq!(drain_all(a, &mut q), (0..10).collect::<Vec<_>>());
    let _ = stopped;
}

#[test]
fn the_audit_accounts_for_stacks_and_owner_nodes_and_finds_a_held_node() {
    let b = Boxed::new();
    let a = b.get();
    let mut q = Deque::new();
    a.post(GEN, &m(WM_USER, 1), true).unwrap();
    q.drain(a, GEN);
    a.post(GEN, &m(WM_USER, 2), true).unwrap();
    assert!(
        a.freeze_audit(GEN, GEN + 1),
        "one on top, one in the deque, the rest free"
    );

    a.init(GEN, 100, 0, 0);
    let _stopped = a.pop_free(GEN).unwrap();
    assert!(!a.freeze_audit(GEN, GEN + 1));
}

#[test]
fn an_owner_killed_between_its_free_and_a_later_pop_cannot_fool_the_audit() {
    // the state is FREE before the node is on the stack: a poster that pops it and stops shows
    let b = Boxed::new();
    let a = b.get();
    let mut q = Deque::new();
    a.post(GEN, &m(WM_USER, 1), true).unwrap();
    q.drain(a, GEN);
    q.remove(a, GEN, 0);
    let _stopped = a.pop_free(GEN).unwrap();
    assert!(!a.freeze_audit(GEN, GEN + 1));
}

#[test]
fn nonsense_in_the_area_never_faults_or_passes_the_audit() {
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..2000 {
        let b = Boxed::new();
        let a = b.get();
        for _ in 0..(1 + round % 64) {
            let n = b.words().len();
            let i = if rnd() & 1 == 0 {
                (rnd() as usize) % 16 * 16 // the header lines
            } else {
                (rnd() as usize) % n
            };
            b.words()[i] = rnd();
        }
        // no panic, no wild access, whatever the words say
        let mut q = Deque::new();
        let _ = a.post(GEN, &m(WM_USER, 1), false);
        q.drain(a, GEN);
        let _ = q.at(a, 0);
        q.remove(a, GEN, 0);
        let _ = a.server_pending(GEN, QS_POST, QS_POST);
        let _ = a.freeze_audit(GEN, GEN + 1);
    }
}

#[test]
fn a_cycle_or_an_index_out_of_range_fails_the_audit() {
    let b = Boxed::new();
    let a = b.get();
    // node 0's first word holds next:16 | state:16 ...; nodes start after five 128-byte lines
    let first_node = 5 * 128 / 8;
    b.words()[first_node] = 0; // 0 -> 0: a cycle on the free stack
    assert!(!a.freeze_audit(GEN, GEN + 1));
    let b = Boxed::new();
    let a = b.get();
    b.words()[first_node] = NODES as u64 + 5;
    assert!(!a.freeze_audit(GEN, GEN + 1));
}

#[test]
fn a_post_reports_the_sleeping_owner_only_when_its_mask_looks_at_posts() {
    let b = Boxed::new();
    let a = b.get();
    assert_eq!(a.post(GEN, &m(WM_USER, 1), false), Ok(false));
    a.set_waiter(GEN, QS_TIMER);
    assert_eq!(a.post(GEN, &m(WM_USER, 2), false), Ok(false));
    a.set_waiter(GEN, QS_POST);
    assert_eq!(a.post(GEN, &m(WM_USER, 3), false), Ok(true));
    assert_eq!(
        a.post(GEN, &m(WM_USER, 4), true),
        Ok(false),
        "a thread's post to itself"
    );
    a.clear_waiter(GEN);
    assert_eq!(a.post(GEN, &m(WM_USER, 5), false), Ok(false));
}

/// §5d A9: T1 was reaped, T2 owns the area and sleeps; whatever T1 still does, T2 is woken.
#[test]
fn a_reaped_owner_cannot_take_the_waiter_from_the_next_one() {
    let b = Boxed::new();
    let a = b.get();
    let (old, new) = (GEN, GEN + 2);
    a.init(new, 100, 0, 0);
    a.set_waiter(new, QS_POST);
    a.clear_waiter(old);
    assert!(a.waiter_for_timer(new), "a late clear leaves the word");
    a.set_waiter(old, QS_TIMER);
    assert_eq!(
        a.post(new, &m(WM_USER, 1), false),
        Ok(true),
        "a late set changes neither owner nor mask"
    );
    a.clear_waiter(new);
    // T1's word on an idle area is nobody's: a poster ignores it, the new owner replaces it
    a.set_waiter(old, QS_POST);
    assert_eq!(a.post(new, &m(WM_USER, 2), false), Ok(false));
    assert!(!a.waiter_for_timer(new));
    a.set_waiter(new, QS_POST);
    assert_eq!(a.post(new, &m(WM_USER, 3), false), Ok(true));
}

/// §5d A9: a late mark from the reaped owner must not hide a node a stopped poster holds.
#[test]
fn a_reaped_owners_mark_cannot_make_the_audit_clean() {
    let b = Boxed::new();
    let a = b.get();
    let new = GEN + 2;
    a.init(new, 100, 0, 0);
    let held = a.pop_free(new).unwrap();
    a.mark_owner(GEN, held);
    assert!(!a.freeze_audit(new, new + 1));
}

#[test]
fn a_late_free_leaves_the_next_owners_mark() {
    let b = Boxed::new();
    let a = b.get();
    let new = GEN + 2;
    a.init(new, 100, 0, 0);
    let held = a.pop_free(new).unwrap();
    a.mark_owner(new, held);
    a.free_node(GEN, held);
    assert!(a.freeze_audit(new, new + 1), "still the owner's");
}

#[test]
fn a_reaped_thread_cannot_take_the_word_from_the_next_owner() {
    let p = Priv::zeroed();
    p.set_word(0x1000, 5);
    p.set_word(0x2000, 4);
    assert_eq!(p.word.load(Ordering::Relaxed), 0x1000 | 5 << 48);
    p.set_word(0x3000, 6);
    assert_eq!(p.word.load(Ordering::Relaxed), 0x3000 | 6 << 48);
    // a post for another generation does not touch the word's address (0x3000 would fault)
    p.wake(5);
    p.wake(7);
}

/// The hung rule: the server's `get_queue_status` for the local half, with the queue's own masks.
#[test]
fn a_local_message_counts_for_hung_only_when_the_masks_look_at_it() {
    const SEND: u32 = 0x40;
    let b = Boxed::new();
    let a = b.get();
    assert!(!a.server_pending(GEN, QS_POST, QS_POST), "empty");
    a.post(GEN, &m(WM_USER, 1), false).unwrap();
    assert!(
        a.server_pending(GEN, 0, QS_POST),
        "changed: new since a look"
    );
    assert!(a.server_pending(GEN, QS_POST, 0), "wake: it is there");
    assert!(
        !a.server_pending(GEN, SEND, SEND),
        "MsgWait(QS_SENDMESSAGE)"
    );
    let mut q = Deque::new();
    q.drain(a, GEN);
    // GetMessage(W1) asleep with a post for W2 drained: wake_mask has no post bit
    assert!(
        !a.server_pending(GEN, SEND, QS_POST),
        "a look already saw it"
    );
    assert!(a.server_pending(GEN, QS_POST, 0), "a wake mask for posts");
    while !q.is_empty() {
        q.remove(a, GEN, 0);
    }
    assert!(!a.server_pending(GEN, QS_POST, QS_POST));
}

/// A server state over its own mapping, for what the shared one's other tests would disturb.
struct PrivateSrv(*mut MsgqSrv);
impl PrivateSrv {
    fn new() -> PrivateSrv {
        // SAFETY: a fresh shared anonymous mapping stands in for the shm object.
        let map = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                srv::SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANON,
                -1,
                0,
            )
        } as *mut u8;
        assert_ne!(map as *mut libc::c_void, libc::MAP_FAILED);
        // SAFETY: the mapping above.
        PrivateSrv(unsafe { srv::vmm_msgq_srv_new(map) })
    }
    fn get(&mut self) -> &mut MsgqSrv {
        // SAFETY: live until drop, used by one test thread.
        unsafe { &mut *self.0 }
    }
}
impl Drop for PrivateSrv {
    fn drop(&mut self) {
        // SAFETY: from vmm_msgq_srv_new, unused after this.
        unsafe { srv::vmm_msgq_srv_free(self.0) };
    }
}

#[test]
fn a_released_area_rests_and_reuse_goes_round_the_pool() {
    let mut s = PrivateSrv::new();
    let s = s.get();
    let t0 = 1_000_000_000u64;
    let rest = os::ticks_from_100ns(srv::REST_100NS);
    let (a, ga) = s.alloc_at(4, 0, 0, t0).unwrap();
    let (b, _) = s.alloc_at(8, 0, 0, t0).unwrap();
    assert_eq!((a, b), (0, 1), "next-fit from the start");
    s.release_at(a as u32, t0);
    let (c, _) = s.alloc_at(12, 0, 0, t0 + rest).unwrap();
    assert_eq!(c, 2, "next-fit: on, not back to the lowest free");
    // the pool taken, but for the area released at t0 and released again just now
    let mut tid = 16;
    let mut last = c;
    for _ in 3..srv::AREAS {
        last = s.alloc_at(tid, 0, 0, t0).unwrap().0;
        tid += 4;
    }
    assert_eq!(last as usize, srv::AREAS - 1);
    let (d, gd) = s.alloc_at(tid, 0, 0, t0 + rest).unwrap();
    assert_eq!(d, a, "rested");
    assert_eq!(gd, ga + 2, "released, then taken");
    s.release_at(d as u32, t0 + rest);
    assert_eq!(
        s.alloc_at(tid + 4, 0, 0, t0 + rest + rest - 1),
        None,
        "not rested yet: the server path, which is always right"
    );
    assert_eq!(s.alloc_at(tid + 4, 0, 0, t0 + rest + rest).unwrap().0, d);
}

fn scale(n: u64) -> u64 {
    n * std::env::var("MSGQ_STRESS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

#[test]
fn stress_every_message_exactly_once_and_fifo_per_poster() {
    const POSTERS: u64 = 4;
    let per = scale(100_000);
    let b = Arc::new(Boxed::new());
    let mut hs = vec![];
    for p in 0..POSTERS {
        let b = b.clone();
        hs.push(std::thread::spawn(move || {
            let a = b.get();
            for i in 0..per {
                let mut msg = m(WM_USER, i);
                msg.lparam = p;
                msg.poster = p as u32;
                loop {
                    match a.post(GEN, &msg, false) {
                        Ok(_) => break,
                        Err(Refused::Full) => std::thread::yield_now(),
                        Err(e) => panic!("{e:?}"),
                    }
                }
            }
        }));
    }
    let a = b.get();
    let mut q = Deque::new();
    let mut next = [0u64; POSTERS as usize];
    let mut got = 0;
    let mut x = 1u32;
    while got < POSTERS * per {
        q.drain(a, GEN);
        // an out-of-order removal pattern: a filter that takes every poster's oldest from the
        // middle of the deque still keeps FIFO per poster
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        let want = (x >> 16) as u64 % POSTERS;
        let mut pos = 0;
        let mut found = None;
        while let Some(v) = q.at(a, pos) {
            if v.lparam == want {
                found = Some((pos, v));
                break;
            }
            pos += 1;
        }
        if let Some((pos, v)) = found {
            assert_eq!(v.wparam, next[want as usize], "poster {want}");
            assert_eq!(v.poster as u64, want, "the node's fields travel together");
            next[want as usize] += 1;
            q.remove(a, GEN, pos);
            got += 1;
        }
    }
    for h in hs {
        h.join().unwrap();
    }
    q.drain(a, GEN);
    assert!(q.is_empty());
    assert!(
        a.freeze_audit(GEN, GEN + 1),
        "every node back after the run"
    );
}

#[test]
fn stress_no_lost_wake_on_the_dekker_pair() {
    let rounds = scale(20_000);
    let b = Arc::new(Boxed::new());
    let word = Arc::new(AtomicU32::new(0));
    let posted = Arc::new(AtomicU64::new(0));
    let poster = {
        let (b, word, posted) = (b.clone(), word.clone(), posted.clone());
        std::thread::spawn(move || {
            for i in 0..rounds {
                // waits for the owner to have taken the previous one, so each post can race its sleep
                while posted.load(Ordering::Acquire) != i {
                    std::hint::spin_loop();
                }
                posted.store(i + 1, Ordering::Release);
                if i % 64 == 0 {
                    std::thread::sleep(Duration::from_micros(20));
                }
                loop {
                    match b.get().post(GEN, &m(WM_USER, i), false) {
                        Ok(sleeping) => {
                            if sleeping {
                                let wd = &word;
                                wd.store(0, Ordering::Release);
                                os::wake_all(wd, false);
                            }
                            break;
                        }
                        Err(Refused::Full) => std::thread::yield_now(),
                        Err(e) => panic!("{e:?}"),
                    }
                }
            }
        })
    };
    let a = b.get();
    let mut q = Deque::new();
    for i in 0..rounds {
        // the owner's side of K3's TID loop: mark, publish, re-check, sleep
        loop {
            q.drain(a, GEN);
            if let Some(v) = q.at(a, 0) {
                assert_eq!(v.wparam, i);
                q.remove(a, GEN, 0);
                break;
            }
            word.store(1, Ordering::Release);
            a.set_waiter(GEN, QS_POST);
            if !a.undrained(GEN) {
                let dl = os::now() + os::ticks_from_100ns(50_000_000); // 5 s: only a lost wake gets here
                assert_ne!(
                    os::wait(&word, 1, false, Some(dl)),
                    os::Woke::Timeout,
                    "lost wake at {i}"
                );
            }
            a.clear_waiter(GEN);
        }
    }
    poster.join().unwrap();
}

// ---------------------------------------------------------------- the entry points

static SERIAL: Mutex<()> = Mutex::new(());

/// The process's one object, with the server's state beside it as in a real process.
struct World(*mut MsgqSrv);
// SAFETY: tests take SERIAL around every use of the server state.
unsafe impl Send for World {}
// SAFETY: as above.
unsafe impl Sync for World {}
static WORLD: OnceLock<World> = OnceLock::new();

fn world() -> *mut MsgqSrv {
    WORLD
        .get_or_init(|| {
            crate::sync::host::test_host::install();
            // SAFETY: a fresh shared anonymous mapping stands in for the shm object.
            let map = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    srv::SIZE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_ANON,
                    -1,
                    0,
                )
            } as *mut u8;
            assert_ne!(map as *mut libc::c_void, libc::MAP_FAILED);
            // SAFETY: the mapping above.
            let s = unsafe { srv::vmm_msgq_srv_new(map) };
            assert!(!s.is_null());
            assert_eq!(vmm_nt_msgq_table_begin(), 1);
            // SAFETY: the mapping above, kept for the test process's life.
            assert_eq!(unsafe { vmm_nt_msgq_table_end(map) }, 1);
            World(s)
        })
        .0
}

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

static NEXT_TID: AtomicU32 = AtomicU32::new(0x1000);

fn new_tid() -> u32 {
    // +4 per thread would collide only after DIR threads; each test releases its own
    NEXT_TID.fetch_add(4, Ordering::Relaxed)
}

/// A fresh thread with a bound area, on the caller's behalf.
struct Bound {
    tid: u32,
    idx: u32,
}

fn bind() -> Bound {
    let s = world();
    let tid = new_tid();
    let (mut idx, mut g) = (0, 0);
    // SAFETY: the live object, locals as out parameters.
    assert_eq!(
        // SAFETY: the live object, or a local out parameter and a plain callback.
        unsafe { srv::vmm_msgq_srv_alloc(s, tid, 0, 0, &mut idx, &mut g) },
        1
    );
    vmm_nt_msgq_bind(idx as i32, g);
    assert_eq!(tls() & 0xffff, idx as usize + 1, "bound");
    Bound { tid, idx }
}

impl Drop for Bound {
    fn drop(&mut self) {
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_release(world(), self.idx) };
        set_tls(0);
    }
}

fn on_a_thread<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    // each test is a thread with a queue of its own, so TLS starts clean
    std::thread::spawn(f).join().unwrap()
}

unsafe extern "C" fn all_alive(filter: u32, win: u32) -> u32 {
    if filter != 0 && filter != u32::MAX && filter != 1 && filter != win {
        CHECK_NO
    } else {
        CHECK_MATCH
    }
}

/// Window 66 is gone; window 21 is a child of window 20.
unsafe extern "C" fn tree(filter: u32, win: u32) -> u32 {
    if win == 66 {
        return CHECK_GONE;
    }
    if filter == 20 && win == 21 {
        return CHECK_MATCH;
    }
    // SAFETY: a plain function.
    unsafe { all_alive(filter, win) }
}

fn post(tid: u32, win: u32, msg: u32, wparam: u64) -> i32 {
    vmm_nt_msgq_post(tid, tid, win, msg, wparam, 0, 0, 0, 0)
}

fn begin(clear: u32) {
    vmm_nt_msgq_peek_begin(clear, 12345);
}

fn peek(win: u32, first: u32, last: u32) -> Option<Msg> {
    let mut out = Msg::default();
    // SAFETY: a local out parameter, a plain callback.
    (unsafe { vmm_nt_msgq_peek(win, first, last, tree, &mut out) } == 1).then_some(out)
}

fn take(win: u32, first: u32, last: u32) -> Option<u64> {
    begin(0);
    let r = peek(win, first, last);
    if r.is_some() {
        vmm_nt_msgq_commit(1);
    }
    r.map(|m| m.wparam)
}

fn bits(clear: u32) -> (u32, u32) {
    let (mut w, mut c) = (0, 0);
    // SAFETY: locals as out parameters, a plain callback.
    unsafe { vmm_nt_msgq_bits(clear, tree, &mut w, &mut c) };
    (w, c)
}

#[test]
fn what_stays_on_the_server() {
    for msg in [0x8000_0001, WM_HOTKEY, WM_QUIT, WM_DDE_FIRST, WM_DDE_LAST] {
        assert!(!eligible(msg), "{msg:#x}");
    }
    for msg in [
        0,
        WM_USER,
        WM_DDE_FIRST - 1,
        WM_DDE_LAST + 1,
        0xc000,
        0x7fff_ffff,
    ] {
        assert!(eligible(msg), "{msg:#x}");
    }
}

#[test]
fn no_area_means_the_server_path_and_no_local_answers() {
    on_a_thread(|| {
        let _s = serial();
        world();
        assert_eq!(post(0x77770, 0, WM_USER, 1), 0, "no directory entry");
        assert_eq!(take(0, 0, u32::MAX), None);
        assert_eq!(bits(0), (0, 0));
        assert_eq!(vmm_nt_msgq_signaled(u32::MAX, u32::MAX), 0);
        assert_eq!(vmm_nt_msgq_kill_timer(0x77770, 1, 0x113, 1), 0);
        let mut id = 0;
        // SAFETY: a local out parameter.
        assert_eq!(
            // SAFETY: the live object, or a local out parameter and a plain callback.
            unsafe { vmm_nt_msgq_set_timer(0, 0x113, 0, 10, 0, &mut id) },
            0
        );
    });
}

#[test]
fn the_filter_is_the_servers() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        // thread message, window 20, its child 21, window 30
        assert_eq!(post(b.tid, 0, WM_USER, 1), 1);
        assert_eq!(post(b.tid, 20, WM_USER, 2), 1);
        assert_eq!(post(b.tid, 21, WM_USER, 3), 1);
        assert_eq!(post(b.tid, 30, WM_USER + 5, 4), 1);
        begin(0);
        assert_eq!(
            peek(u32::MAX, 0, u32::MAX).unwrap().wparam,
            1,
            "-1: thread messages"
        );
        assert_eq!(
            peek(1, 0, u32::MAX).unwrap().wparam,
            1,
            "1: thread messages"
        );
        assert_eq!(peek(20, 0, u32::MAX).unwrap().wparam, 2);
        assert_eq!(peek(30, 0, u32::MAX).unwrap().wparam, 4);
        assert!(peek(40, 0, u32::MAX).is_none());
        assert_eq!(peek(0, WM_USER + 1, u32::MAX).unwrap().wparam, 4, "range");
        assert!(peek(0, WM_USER + 6, u32::MAX).is_none());
        // child match in order, after removing the parent's
        assert_eq!(take(20, 0, u32::MAX), Some(2));
        assert_eq!(take(20, 0, u32::MAX), Some(3));
        assert_eq!(take(0, 0, u32::MAX), Some(1));
        assert_eq!(take(0, 0, u32::MAX), Some(4));
    });
}

#[test]
fn pm_noremove_leaves_it_and_a_dead_windows_message_is_dropped() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        post(b.tid, 66, WM_USER, 1);
        post(b.tid, 20, WM_USER, 2);
        begin(0);
        assert_eq!(
            peek(0, 0, u32::MAX).unwrap().wparam,
            2,
            "the dead window's message is gone"
        );
        vmm_nt_msgq_commit(0);
        assert_eq!(take(0, 0, u32::MAX), Some(2));
        assert_eq!(take(0, 0, u32::MAX), None);
    });
}

#[test]
fn bits_follow_the_servers_rules() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        assert_eq!(bits(0), (0, 0));
        post(b.tid, 20, WM_USER, 1);
        // an arrival counts as changed and as present before any drain
        assert_eq!(bits(0), (QS_POST, QS_POST));
        // GetQueueStatus reports, then clears only the changed bits it was asked for
        assert_eq!(bits(0x0008), (QS_POST, QS_POST));
        assert_eq!(bits(0x0100), (QS_POST, 0x0100));
        assert_eq!(bits(0), (QS_POST, 0));
        // a new post raises changed again
        post(b.tid, 20, WM_USER, 2);
        assert_eq!(bits(0), (QS_POST, QS_POST));
        // a peek's clear drains first, so this arrival is covered by it
        post(b.tid, 20, WM_USER, 3);
        begin(QS_POST);
        assert_eq!(bits(0), (QS_POST, 0));
        // removing the last clears both words, as clear_queue_bits does, even with a filtered peek
        post(b.tid, 20, WM_USER, 4);
        for w in 1..=4 {
            assert_eq!(take(20, WM_USER, WM_USER), Some(w));
        }
        assert_eq!(bits(0), (0, 0));
    });
}

#[test]
fn a_dead_windows_message_does_not_show_in_the_bits() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        post(b.tid, 66, WM_USER, 1);
        assert_eq!(bits(0), (0, 0));
    });
}

#[test]
fn signaled_follows_the_masks() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        assert_eq!(vmm_nt_msgq_signaled(QS_POST, QS_POST), 0);
        post(b.tid, 20, WM_USER, 1);
        assert_eq!(vmm_nt_msgq_signaled(0, QS_POST), 1, "undrained is changed");
        assert_eq!(vmm_nt_msgq_signaled(QS_POST, 0), 1, "undrained is present");
        assert_eq!(
            vmm_nt_msgq_signaled(0x0001, 0x0001),
            0,
            "QS_KEY does not look at posts"
        );
        begin(QS_POST);
        assert_eq!(
            vmm_nt_msgq_signaled(0, QS_POST),
            0,
            "a peek cleared it: a changed wait sleeps"
        );
        assert_eq!(vmm_nt_msgq_signaled(QS_POST, 0), 1, "still present");
    });
}

#[test]
fn a_server_list_with_messages_keeps_later_posts_out() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(world(), b.idx, 1) };
        assert_eq!(post(b.tid, 20, WM_USER, 1), 0);
        // SAFETY: as above.
        unsafe { srv::vmm_msgq_srv_posted(world(), b.idx, 0) };
        assert_eq!(post(b.tid, 20, WM_USER, 1), 1);
    });
}

#[test]
fn the_server_sees_pending_and_undrained_and_the_access_time() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let s = world();
        // SAFETY: the live object, for all of these.
        unsafe {
            assert_eq!(srv::vmm_msgq_srv_pending(s, b.idx, QS_POST, QS_POST), 0);
            assert_eq!(srv::vmm_msgq_srv_undrained(s, b.idx), 0);
            post(b.tid, 20, WM_USER, 1);
            assert_eq!(srv::vmm_msgq_srv_pending(s, b.idx, QS_POST, QS_POST), 1);
            assert_eq!(srv::vmm_msgq_srv_undrained(s, b.idx), 1);
            begin(0);
            assert_eq!(
                srv::vmm_msgq_srv_pending(s, b.idx, QS_POST, QS_POST),
                1,
                "held by the owner"
            );
            assert_eq!(srv::vmm_msgq_srv_undrained(s, b.idx), 0);
            assert_eq!(srv::vmm_msgq_srv_access(s, b.idx), 12345);
            assert_eq!(take(0, 0, u32::MAX), Some(1));
            assert_eq!(srv::vmm_msgq_srv_pending(s, b.idx, QS_POST, QS_POST), 0);
            // out-of-range and released indexes are answers, not faults
            assert_eq!(srv::vmm_msgq_srv_pending(s, 99_999, QS_POST, QS_POST), 0);
            assert_eq!(srv::vmm_msgq_srv_access(s, 99_999), 0);
            srv::vmm_msgq_srv_posted(s, 99_999, 1);
            srv::vmm_msgq_srv_release(s, 99_999);
            // a null object too: a process with the switch off has none
            assert_eq!(
                srv::vmm_msgq_srv_pending(core::ptr::null_mut(), 0, QS_POST, QS_POST),
                0
            );
        }
    });
}

#[test]
fn a_released_area_is_reused_with_a_new_generation_and_a_stale_poster_misses() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let (tid, idx) = (b.tid, b.idx);
        post(tid, 20, WM_USER, 1);
        drop(b);
        assert_eq!(post(tid, 20, WM_USER, 2), 0, "the directory entry is gone");
        // SAFETY: the live object, read under SERIAL.
        assert_eq!(
            // SAFETY: the live object, or a local out parameter and a plain callback.
            unsafe { &*world() }.state_of(idx as usize),
            0,
            "clean: free again"
        );
        let b2 = bind();
        assert_ne!(b2.idx, idx, "it rests first: next-fit moves on");
        assert_eq!(take(0, 0, u32::MAX), None, "nothing of the old owner's");
        assert_eq!(post(b2.tid, 20, WM_USER, 3), 1);
        assert_eq!(take(0, 0, u32::MAX), Some(3));
    });
}

#[test]
fn an_area_with_a_stopped_poster_is_never_reused() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let idx = b.idx;
        let (a, _, g) = lookup(b.tid).unwrap();
        a.pop_free(g).unwrap();
        drop(b);
        // SAFETY: the live object, read under SERIAL.
        assert_eq!(unsafe { &*world() }.state_of(idx as usize), 2);
        let b2 = bind();
        assert_ne!(b2.idx, idx);
    });
}

#[test]
fn a_directory_collision_and_tid_zero_stay_on_the_server() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let s = world();
        let (mut i, mut g) = (0, 0);
        let twin = b.tid + (srv::DIR as u32) * 4;
        // SAFETY: the live object, locals as out parameters.
        unsafe {
            assert_eq!(srv::vmm_msgq_srv_alloc(s, twin, 0, 0, &mut i, &mut g), 0);
            assert_eq!(srv::vmm_msgq_srv_alloc(s, 0, 0, 0, &mut i, &mut g), 0);
        }
        assert_eq!(post(twin, 0, WM_USER, 1), 0, "the entry's tid is compared");
    });
}

#[test]
fn bind_refuses_nonsense() {
    on_a_thread(|| {
        let _s = serial();
        world();
        vmm_nt_msgq_bind(-1, 1);
        assert_eq!(tls(), TLS_OFF);
        set_tls(0);
        vmm_nt_msgq_bind(AREAS as i32, 1);
        assert_eq!(tls(), TLS_OFF);
        set_tls(0);
        vmm_nt_msgq_bind(0, 0);
        assert_eq!(tls(), TLS_OFF);
        set_tls(0);
        vmm_nt_msgq_bind(0, 70000);
        assert_eq!(tls(), TLS_OFF);
        set_tls(0);
    });
}

#[test]
fn a_replaced_thread_loses_its_queue() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let (idx, old) = (b.idx, tls());
        let tid = b.tid;
        post(tid, 20, WM_USER, 1);
        drop(b);
        let b2 = std::thread::spawn(move || {
            // the same area again: past its rest, and round the next-fit pool to it
            // SAFETY: the live object, under SERIAL.
            let s = unsafe { &mut *world() };
            let later = os::now() + 2 * os::ticks_from_100ns(srv::REST_100NS);
            loop {
                let (i, g) = s.alloc_at(new_tid(), 0, 0, later).unwrap();
                if i as u32 == idx {
                    vmm_nt_msgq_bind(i as i32, g as u32);
                    break (i as u32, 0);
                }
                // long ago: the other tests must find rested areas
                s.release_at(i as u32, 1);
            }
        })
        .join()
        .unwrap();
        // the old thread still runs (killed, not yet gone): it sees nothing and writes nothing
        set_tls(old);
        assert_eq!(take(0, 0, u32::MAX), None);
        assert_eq!(bits(0), (0, 0));
        assert_eq!(vmm_nt_msgq_state(), STATE_ACTIVE);
        set_tls(0);
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_release(world(), b2.0) };
    });
}

fn detach(out: &mut [Msg]) -> (usize, Vec<DetachTimer>, u32) {
    let mut t = [DetachTimer::default(); timers::MAX];
    let (mut tn, mut changed) = (0, 0);
    // SAFETY: the buffers above and the caller's, with their sizes.
    let n = unsafe {
        vmm_nt_msgq_detach(
            out.as_mut_ptr(),
            out.len() as u32,
            t.as_mut_ptr(),
            t.len() as u32,
            &mut tn,
            &mut changed,
        )
    };
    (n as usize, t[..tn as usize].to_vec(), changed)
}

#[test]
fn detach_hands_over_everything_in_order_and_closes() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        for i in 1..=3 {
            post(b.tid, 20, WM_USER, i);
        }
        begin(0);
        post(b.tid, 20, WM_USER, 4);
        let mut out = [Msg::default(); NODES];
        let (n, _, _) = detach(&mut out);
        assert_eq!(
            out[..n].iter().map(|m| m.wparam).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            post(b.tid, 20, WM_USER, 5),
            0,
            "closed: later posts go to the server"
        );
        assert_eq!(take(0, 0, u32::MAX), None);
        assert_eq!(detach(&mut out), (0, vec![], 0), "twice is fine");
    });
}

const WM_TIMER: u32 = 0x113;
const QS_ALLINPUT_MASK: u32 = 0x4ff;

fn timer(win: u32, first: u32, last: u32, remove: i32) -> Option<Msg> {
    let mut out = Msg::default();
    // SAFETY: a local out parameter, a plain callback.
    (unsafe { vmm_nt_msgq_timer(win, first, last, remove, tree, &mut out) } == 1).then_some(out)
}

fn set_timer(win: u32, id: u64, ms: u32) -> Option<u64> {
    let mut got = 0;
    // SAFETY: a local out parameter.
    (unsafe { vmm_nt_msgq_set_timer(win, WM_TIMER, id, ms, 77, &mut got) } == 1).then_some(got)
}

#[test]
fn a_timer_fires_as_a_posted_message_and_re_arms() {
    on_a_thread(|| {
        let _s = serial();
        let _b = bind();
        assert_eq!(set_timer(20, 5, 1), Some(5));
        assert!(timer(0, 0, u32::MAX, 1).is_none(), "not yet");
        std::thread::sleep(Duration::from_millis(3));
        // NOREMOVE keeps it expired, one pending message per timer
        let m = timer(0, 0, u32::MAX, 0).unwrap();
        assert_eq!((m.win, m.msg, m.wparam, m.lparam), (20, WM_TIMER, 5, 77));
        assert!(timer(0, 0, u32::MAX, 0).is_some());
        assert!(timer(0, 0, u32::MAX, 1).is_some());
        assert!(timer(0, 0, u32::MAX, 1).is_none(), "re-armed past now");
    });
}

#[test]
fn a_timer_of_a_dead_window_is_removed_not_fired() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        set_timer(66, 1, 1);
        std::thread::sleep(Duration::from_millis(3));
        assert!(timer(0, 0, u32::MAX, 1).is_none());
        assert_eq!(vmm_nt_msgq_kill_timer(b.tid, 66, WM_TIMER, 1), 0, "gone");
    });
}

#[test]
fn timer_bits_rise_once_per_expiry_and_a_kill_clears_them() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        set_timer(20, 1, 1);
        assert_eq!(bits(0), (0, 0));
        std::thread::sleep(Duration::from_millis(3));
        assert_eq!(bits(QS_TIMER), (QS_TIMER, QS_TIMER));
        assert_eq!(
            bits(0),
            (QS_TIMER, 0),
            "reported and cleared; still expired"
        );
        assert_eq!(
            vmm_nt_msgq_signaled(0, QS_TIMER),
            0,
            "a changed wait sleeps past a reported one"
        );
        assert_eq!(vmm_nt_msgq_signaled(QS_TIMER, 0), 1, "a wake mask sees it");
        assert_eq!(vmm_nt_msgq_kill_timer(b.tid, 20, WM_TIMER, 1), 1);
        assert_eq!(bits(0), (0, 0));
    });
}

#[test]
fn another_threads_kill_and_update_reach_the_owners_table() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let tid = b.tid;
        set_timer(20, 1, 1000);
        set_timer(20, 2, 1000);
        let (kill, upd, miss) = std::thread::spawn(move || {
            (
                vmm_nt_msgq_kill_timer(tid, 20, WM_TIMER, 1),
                vmm_nt_msgq_update_timer(tid, 20, WM_TIMER, 2, 1, 88),
                vmm_nt_msgq_kill_timer(tid, 20, WM_TIMER, 99),
            )
        })
        .join()
        .unwrap();
        assert_eq!((kill, upd, miss), (1, 1, 0));
        std::thread::sleep(Duration::from_millis(3));
        let m = timer(0, 0, u32::MAX, 1).unwrap();
        assert_eq!((m.wparam, m.lparam), (2, 88));
    });
}

#[test]
fn timers_on_the_server_keep_new_ones_there_but_a_local_key_stays_local() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        assert_eq!(set_timer(20, 1, 1000), Some(1));
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_timers(world(), b.idx, 1) };
        assert_eq!(set_timer(20, 2, 1000), None);
        assert_eq!(set_timer(20, 1, 500), Some(1));
    });
}

#[test]
fn a_thread_timers_id_is_local_and_outside_the_servers_range() {
    on_a_thread(|| {
        let _s = serial();
        let _b = bind();
        let id = set_timer(0, 0, 1000).unwrap();
        assert!(id >= 0x8000, "{id:#x}");
        assert_eq!(
            set_timer(0, 12345, 1000).map(|i| i >= 0x8000),
            Some(true),
            "an unknown id is replaced"
        );
        assert_eq!(set_timer(0, id, 500), Some(id), "a known one is kept");
    });
}

fn wait(handles: &[u64], ms: Option<i64>, wake: u32, changed: u32) -> u32 {
    let t = ms.map(|m| -m * 10_000);
    let tp = t.as_ref().map_or(core::ptr::null(), |t| t as *const i64);
    // SAFETY: a live slice, a local timeout or NULL.
    unsafe { vmm_nt_msgq_wait(handles.len() as u32, handles.as_ptr(), 0, tp, wake, changed) }
}

fn event() -> u64 {
    crate::sync::create(
        crate::sync::K_EVENT_AUTO,
        crate::sync::status::EVENT_ALL_ACCESS,
        0,
        0,
        0,
    )
    .unwrap()
}

#[test]
fn a_wait_ends_on_a_post_from_another_thread() {
    on_a_thread(|| {
        let _o = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _s = serial();
        let b = bind();
        let tid = b.tid;
        let ev = event();
        let started = Instant::now();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(
                vmm_nt_msgq_post(tid, tid + 4, 20, WM_USER, 1, 0, 0, 0, 0),
                1
            );
        });
        assert_eq!(
            wait(&[ev, ev], Some(5000), 0, QS_POST),
            1,
            "the last index: the queue"
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "woken, not timed out"
        );
        t.join().unwrap();
        assert_eq!(take(0, 0, u32::MAX), Some(1));
    });
}

#[test]
fn a_signaled_object_before_the_queue_wins_and_timeouts_still_time_out() {
    on_a_thread(|| {
        let _o = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _s = serial();
        let b = bind();
        let (e1, e2) = (event(), event());
        assert_eq!(
            wait(&[e1, e2], Some(5), 0, QS_POST),
            crate::sync::status::STATUS_TIMEOUT
        );
        post(b.tid, 20, WM_USER, 1);
        assert_eq!(wait(&[e1, e2], Some(0), 0, QS_POST), 1);
        let _ = crate::sync::ops::set_event(e1);
        assert_eq!(wait(&[e1, e2], Some(0), 0, QS_POST), 0);
    });
}

#[test]
fn a_mask_without_posts_sleeps_through_a_post() {
    on_a_thread(|| {
        let _o = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _s = serial();
        let b = bind();
        let e = event();
        post(b.tid, 20, WM_USER, 1);
        assert_eq!(
            wait(&[e, e], Some(5), 0x40, 0x40),
            crate::sync::status::STATUS_TIMEOUT
        );
    });
}

#[test]
fn a_wait_ends_at_a_local_timer_and_only_with_qs_timer() {
    on_a_thread(|| {
        let _o = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _s = serial();
        let _b = bind();
        let e = event();
        set_timer(20, 1, 5);
        let t0 = Instant::now();
        assert_eq!(wait(&[e, e], Some(5000), 0, QS_TIMER), 1);
        assert!(t0.elapsed() >= Duration::from_millis(4));
        assert!(t0.elapsed() < Duration::from_secs(4));
        // reported once by the peek: the next changed wait does not spin on it
        begin(QS_TIMER);
        assert_eq!(
            wait(&[e, e], Some(1), 0, QS_POST),
            crate::sync::status::STATUS_TIMEOUT
        );
    });
}

#[test]
fn an_earlier_timer_from_another_thread_shortens_the_owners_sleep() {
    on_a_thread(|| {
        let _o = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _s = serial();
        let b = bind();
        let tid = b.tid;
        let e = event();
        set_timer(20, 1, 60_000);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(vmm_nt_msgq_update_timer(tid, 20, WM_TIMER, 1, 10, 0), 1);
        });
        let t0 = Instant::now();
        assert_eq!(wait(&[e, e], Some(5000), 0, QS_TIMER), 1);
        assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
        t.join().unwrap();
    });
}

/// §5d A14: a wait Wine runs knows only the queue object, so a detach takes the timers along: both
/// the due one a forwarded wait must not sleep through and the distant one. The server's half
/// (`DECL_HANDLER(vmm_msgq_detach)`) runs only on an engine.
#[test]
fn detach_hands_the_timers_and_the_changed_bits_to_the_server() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        set_timer(20, 1, 1);
        set_timer(21, 2, 60_000);
        std::thread::sleep(Duration::from_millis(3));
        post(b.tid, 20, WM_USER, 1);
        begin(0);
        let mut out = [Msg::default(); 4];
        let (n, mut t, changed) = detach(&mut out);
        assert_eq!(n, 1);
        assert_eq!(
            changed & QS_POST,
            QS_POST,
            "the owner kept it, the server must know"
        );
        assert_eq!(changed & QS_TIMER, QS_TIMER);
        t.sort_by_key(|x| x.win);
        assert_eq!((t[0].win, t[0].msg, t[0].id), (20, WM_TIMER, 1));
        assert_eq!(t[0].left, 0, "due: the server fires it at once");
        assert_eq!(t[0].rate_ms, 1);
        assert_eq!(t[1].rate_ms, 60_000, "the period survives the ticks");
        assert!(
            t[1].left > 590_000_000 && t[1].left <= 600_000_000,
            "{}",
            t[1].left
        );
        // nothing is left here for a wait to look at
        assert_eq!(vmm_nt_msgq_signaled(QS_ALLINPUT_MASK, QS_ALLINPUT_MASK), 0);
        assert_eq!(bits(QS_POST | QS_TIMER), (0, 0));
        assert_eq!(timer(0, 0, u32::MAX, 1), None);
        // all later timer calls ask the server
        assert_eq!(vmm_nt_msgq_kill_timer(b.tid, 20, WM_TIMER, 1), 0);
        assert_eq!(vmm_nt_msgq_update_timer(b.tid, 21, WM_TIMER, 2, 5, 0), 0);
        assert_eq!(set_timer(22, 3, 5), None, "closed");
    });
}

/// Without a peek since the post, the bits are as the owner left them: a look that cleared them
/// must not raise them again on the server.
#[test]
fn detach_does_not_raise_a_changed_bit_a_look_already_cleared() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        post(b.tid, 20, WM_USER, 1);
        begin(QS_POST);
        let mut out = [Msg::default(); 4];
        let (n, t, changed) = detach(&mut out);
        assert_eq!((n, t.len(), changed), (1, 0, 0));
    });
}

/// After a detach the local queue never ends a K3 wait for a timer: that is the server's now.
#[test]
fn a_wait_after_detach_times_out_without_a_local_timer() {
    on_a_thread(|| {
        let _s = serial();
        let _b = bind();
        set_timer(20, 1, 1);
        detach(&mut [Msg::default(); 1]);
        let e = event();
        std::thread::sleep(Duration::from_millis(3));
        assert_eq!(
            wait(&[e], Some(5), QS_TIMER, QS_TIMER),
            crate::sync::status::STATUS_TIMEOUT
        );
    });
}

#[test]
fn stress_cross_thread_posts_with_a_sleeping_owner_never_lose_a_wake() {
    on_a_thread(|| {
        let _o = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _s = serial();
        let b = bind();
        let tid = b.tid;
        let e = event();
        let per = scale(5_000);
        let done = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicUsize::new(0));
        let mut hs = vec![];
        for p in 0..3u64 {
            let (done, sent) = (done.clone(), sent.clone());
            hs.push(std::thread::spawn(move || {
                for i in 0..per {
                    // never full or refused here, or the message would have to go to a server
                    while vmm_nt_msgq_post(tid, tid + 4, 20, WM_USER, i, p, 0, 0, 0) == 0 {
                        std::thread::yield_now();
                    }
                    sent.fetch_add(1, Ordering::Relaxed);
                    if i % 16 == 0 {
                        std::thread::sleep(Duration::from_micros(50));
                    }
                }
                done.store(true, Ordering::Relaxed);
            }));
        }
        let mut next = [0u64; 3];
        let mut got = 0;
        while got < 3 * per {
            begin(QS_POST);
            let mut out = Msg::default();
            // SAFETY: a local out parameter, a plain callback.
            if unsafe { vmm_nt_msgq_peek(0, 0, u32::MAX, all_alive, &mut out) } == 1 {
                assert_eq!(out.wparam, next[out.lparam as usize]);
                next[out.lparam as usize] += 1;
                vmm_nt_msgq_commit(1);
                got += 1;
            } else {
                let r = wait(&[e, e], Some(10_000), 0, QS_POST);
                assert_eq!(r, 1, "lost wake after {got} of {}", 3 * per);
            }
        }
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(sent.load(Ordering::Relaxed) as u64, 3 * per);
    });
}

// diff-fuzz msgq seed 4 (tests/engine/difffuzz/regress/msgq.cases): posts
// left only for a window that is gone read as an empty queue, as after the server's queue_cleanup_window
// (clear_queue_bits takes the wake and the changed bits).

static CHECKS: AtomicU32 = AtomicU32::new(0);

/// [`tree`], counted.
unsafe extern "C" fn counted(filter: u32, win: u32) -> u32 {
    CHECKS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: a plain function.
    unsafe { tree(filter, win) }
}

/// Case "1 d3d94f900081": a post the thread's GetMessage left (its changed bit cleared), another
/// post, both windows' then gone; a zero-timeout MsgWaitForMultipleObjects(QS_ALLPOSTMESSAGE) waits
/// on the changed bit alone (oracle 258), a GetMessage-style wait on the wake bit.
#[test]
fn a_gone_windows_posts_do_not_signal() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        keep_check(tree);
        post(b.tid, 66, WM_USER + 1, 1);
        begin(QS_POST);
        post(b.tid, 66, WM_USER + 2, 2);
        assert_eq!(
            vmm_nt_msgq_signaled(0, QS_POST),
            0,
            "changed: msgwait = 258"
        );
        assert_eq!(
            vmm_nt_msgq_signaled(QS_POST, 0),
            0,
            "present: nothing to take"
        );
        assert_eq!(bits(0), (0, 0));
        assert_eq!(take(0, 0, u32::MAX), None);
    });
}

/// BP4c msgq seed 74 case 1935 (regress 6): WM_QUIT (or a DDE message) on the server, then a post
/// to a window that goes: Wine's one posted list is not empty, so the post's changed bit stays
/// (oracle 'qs 8 = 80008'). The local list empties, the server's does not; when the server's list
/// later empties (`vmm_msgq_srv_settle`), the union is empty and `CARRY_CLEAR` drops it.
#[test]
fn a_gone_windows_post_keeps_its_changed_bit_while_the_server_holds_posts() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        keep_check(tree);
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(world(), b.idx, 1) };
        begin(QS_POST);
        // SAFETY: as above.
        unsafe { srv::vmm_msgq_srv_posted(world(), b.idx, 0) };
        post(b.tid, 66, WM_USER + 2, 2);
        // SAFETY: as above.
        unsafe { srv::vmm_msgq_srv_posted(world(), b.idx, 1) };
        assert_eq!(vmm_nt_msgq_signaled(0, QS_POST), 1, "changed: msgwait = 0");
        assert_eq!(
            vmm_nt_msgq_signaled(QS_POST, 0),
            0,
            "present: nothing local"
        );
        assert_eq!(bits(0), (0, QS_POST), "qs: the changed word only");
        // the server's list empties (its window or WM_QUIT went too): union empty -> CARRY_CLEAR
        // SAFETY: as above.
        unsafe {
            srv::vmm_msgq_srv_posted(world(), b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(world(), b.idx, QS_POST), 0);
        }
        assert_eq!(vmm_nt_msgq_signaled(0, QS_POST), 0);
        assert_eq!(bits(0), (0, 0));
        assert_eq!(take(0, 0, u32::MAX), None);
    });
}

static WIN100_ALIVE: AtomicBool = AtomicBool::new(true);

/// Window 100's liveness follows [`WIN100_ALIVE`], to replay a window destroyed between drain and
/// peek (regress 12).
unsafe extern "C" fn dynamic_tree(filter: u32, win: u32) -> u32 {
    if win == 100 && !WIN100_ALIVE.load(Ordering::Relaxed) {
        return CHECK_GONE;
    }
    // SAFETY: a plain function.
    unsafe { tree(filter, win) }
}

fn peek_with(win: u32, first: u32, last: u32, check: Check) -> Option<Msg> {
    let mut out = Msg::default();
    // SAFETY: a local out parameter, a plain callback.
    (unsafe { vmm_nt_msgq_peek(win, first, last, check, &mut out) } == 1).then_some(out)
}

fn bits_with(clear: u32, check: Check) -> (u32, u32) {
    let (mut w, mut c) = (0, 0);
    // SAFETY: locals as out parameters, a plain callback.
    unsafe { vmm_nt_msgq_bits(clear, check, &mut w, &mut c) };
    (w, c)
}

/// Diff-fuzz msgq seed 91 (regress 12): a local WM_TIMER for a window that is then destroyed while
/// the server list empties. Under the old keep-in-queue_shm logic the stale `QS_ALLPOSTMESSAGE` bit
/// lived in `queue_shm` (the C side); this test pins the Rust half's carry/drop answer (with and
/// without an intervening `PeekMessage(-1, 0, 0x3e8, PM_NOREMOVE)`), and the engine-level proof is
/// `diff-fuzz.py` regress msgq entry 12.
#[test]
fn entry_12_dead_local_post_does_not_keep_server_changed_bits() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let s = world();

        // 1. With intervening PeekMessage(-1, 0, 0x3e8, PM_NOREMOVE) (exact regress 12 sequence).
        WIN100_ALIVE.store(true, Ordering::Relaxed);
        keep_check(dynamic_tree);
        assert_eq!(post(b.tid, 100, WM_TIMER, 1), 1);
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(s, b.idx, 1) };
        begin(PEEK_CLEAR);
        assert!(peek_with(100, WM_APP + 7, WM_APP + 7, dynamic_tree).is_none());
        // DestroyWindow(100): server empties and settles; local deque still holds dead win 100.
        WIN100_ALIVE.store(false, Ordering::Relaxed);
        // SAFETY: the live object.
        unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
        }
        // PeekMessage(-1, 0, 0x3e8, PM_NOREMOVE): drops dead win 100, clear_bits omits ALLPOST.
        begin(PEEK_CLEAR);
        assert!(peek_with(u32::MAX, 0, 0x3e8, dynamic_tree).is_none());
        assert_eq!(
            vmm_nt_msgq_signaled(0, QS_ALLPOSTMESSAGE),
            0,
            "empty union: msgwait = 258"
        );
        assert_eq!(bits_with(QS_ALLPOSTMESSAGE, dynamic_tree), (0, 0));

        // 2. Without an intervening PeekMessage: signaled() itself drops dead win 100 first.
        WIN100_ALIVE.store(true, Ordering::Relaxed);
        assert_eq!(post(b.tid, 100, WM_TIMER, 2), 1);
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(s, b.idx, 1) };
        begin(QS_POST);
        assert!(peek_with(20, WM_APP, WM_APP, dynamic_tree).is_none());
        WIN100_ALIVE.store(false, Ordering::Relaxed);
        // SAFETY: the live object.
        unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
        }
        assert_eq!(
            vmm_nt_msgq_signaled(0, QS_ALLPOSTMESSAGE),
            0,
            "carried bits dropped once dead local post is purged"
        );
        assert_eq!(bits_with(QS_ALLPOSTMESSAGE, dynamic_tree), (0, 0));

        // 3. Direct GetQueueStatus without an intervening PeekMessage or signaled().
        WIN100_ALIVE.store(true, Ordering::Relaxed);
        assert_eq!(post(b.tid, 100, WM_TIMER, 3), 1);
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(s, b.idx, 1) };
        begin(QS_POST);
        assert!(peek_with(20, WM_APP, WM_APP, dynamic_tree).is_none());
        WIN100_ALIVE.store(false, Ordering::Relaxed);
        // SAFETY: the live object.
        unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
        }
        assert_eq!(bits_with(QS_ALLPOSTMESSAGE, dynamic_tree), (0, 0));

        // 4. Live local post taken by a filtered PM_REMOVE after server emptied.
        assert_eq!(post(b.tid, 20, WM_USER, 4), 1);
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(s, b.idx, 1) };
        begin(QS_POST);
        assert!(peek(30, WM_USER, WM_USER).is_none());
        // SAFETY: the live object.
        unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
        }
        begin(PEEK_CLEAR);
        assert_eq!(peek(20, WM_USER, WM_USER).unwrap().wparam, 4);
        vmm_nt_msgq_commit(1);
        assert_eq!(vmm_nt_msgq_signaled(0, QS_ALLPOSTMESSAGE), 0);
        assert_eq!(bits(QS_ALLPOSTMESSAGE), (0, 0));
        keep_check(tree);
    });
}

/// BP4c msgq seed 74 case 2592 (regress 7, and seed 4 entries 2 and 3): a live local post remains
/// when the server's list empties, so `vmm_msgq_srv_settle` carries the server's changed bits to
/// the owner (and reports the owner's tid when an armed waiter covers them).
#[test]
fn server_empty_with_live_local_post_carries_changed_bits() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let s = world();
        keep_check(tree);
        assert_eq!(post(b.tid, 20, WM_USER, 1), 1);
        begin(QS_POST);
        assert!(peek(30, WM_APP, WM_APP).is_none());
        assert_eq!(vmm_nt_msgq_signaled(0, QS_ALLPOSTMESSAGE), 0);
        // SAFETY: the live object.
        unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
        }
        assert_eq!(
            vmm_nt_msgq_signaled(0, QS_ALLPOSTMESSAGE),
            1,
            "entry 7: msgwait = 0"
        );
        assert_eq!(
            bits(QS_POSTMESSAGE),
            (QS_POST, QS_POST),
            "entry 2: qs 8 = 80008"
        );
        assert_eq!(
            bits(QS_ALLPOSTMESSAGE),
            (QS_POST, QS_ALLPOSTMESSAGE),
            "entry 3: ALLPOST survives"
        );
        assert_eq!(bits(0), (QS_POST, 0));

        // An armed waiter whose mask covers the carried bits gets its tid back for msync wake.
        let (a, _, r#gen) = lookup(b.tid).unwrap();
        a.set_waiter(r#gen, QS_TIMER);
        // SAFETY: the live object.
        assert_eq!(unsafe { srv::vmm_msgq_srv_settle(s, b.idx, QS_POST) }, 0);
        assert_eq!(bits(QS_POST), (QS_POST, QS_POST));
        a.set_waiter(r#gen, QS_ALLPOSTMESSAGE);
        assert_eq!(
            // SAFETY: the live object.
            unsafe { srv::vmm_msgq_srv_settle(s, b.idx, QS_ALLPOSTMESSAGE) },
            b.tid
        );
        a.clear_waiter(r#gen);

        // Detach hands carried bits over for a live post.
        let mut out = [Msg::default(); 4];
        let (n, _, changed) = detach(&mut out);
        assert_eq!((n, changed), (1, QS_ALLPOSTMESSAGE));

        // SAFETY: a stale index and a NULL object answer 0 without faulting.
        unsafe {
            assert_eq!(srv::vmm_msgq_srv_settle(s, 99_999, QS_POST), 0);
            assert_eq!(
                srv::vmm_msgq_srv_settle(core::ptr::null_mut(), b.idx, QS_POST),
                0
            );
        }
    });
}

/// Union empty on the server's removal sends `CARRY_CLEAR`, wiping older local changed bits even if
/// another server post arrives before the owner looks, while a newer local post still raises bits.
#[test]
fn server_union_empty_sends_carry_clear() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let s = world();
        keep_check(tree);
        post(b.tid, 66, WM_USER, 1);
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(s, b.idx, 1) };
        // Dead local post drops, local changed stays because srv_posted == 1.
        assert_eq!(bits(0), (0, QS_POST));
        // Server empties the union -> CARRY_CLEAR.
        // SAFETY: the live object.
        unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
            // A subsequent server post raises srv_posted again before the owner looks:
            // CARRY_CLEAR must still drop the stale local changed bit.
            srv::vmm_msgq_srv_posted(s, b.idx, 1);
        }
        assert_eq!(vmm_nt_msgq_signaled(0, QS_POST), 0);
        assert_eq!(bits(0), (0, 0));

        // A local post arriving after CARRY_CLEAR keeps its own changed bit (CLEAR runs pre-drain).
        // SAFETY: the live object.
        unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
        }
        assert_eq!(post(b.tid, 20, WM_USER, 2), 1);
        assert_eq!(bits(0), (QS_POST, QS_POST));
        assert_eq!(take(0, 0, u32::MAX), Some(2));
    });
}

/// §5d A9: a reaped owner's `take_carry` with an older generation consumes nothing of the next
/// owner's carried bits, and `freeze_audit` moves `carry` to the new generation.
#[test]
fn carry_generation_isolates_reaped_owner() {
    let b = Boxed::new();
    let a = b.get();
    let (old, new) = (GEN, GEN + 2);
    a.init(new, 100, 0, 0);
    a.post(new, &m(WM_USER, 1), true).unwrap();
    assert!(!a.srv_settle(new, QS_POST));
    assert_eq!(a.take_carry(old), 0, "stale owner sees nothing");
    assert_eq!(
        a.take_carry(new),
        QS_POST as u16,
        "current owner still gets the carried bits"
    );
    assert_eq!(a.take_carry(new), 0, "consumed once");
    assert!(!a.srv_settle(new, QS_POST));
    assert!(a.freeze_audit(new, new + 1));
    assert_eq!(
        a.take_carry(new),
        0,
        "freeze_audit advances carry's generation"
    );
}

static DETACH_SETTLE_IDX: AtomicU32 = AtomicU32::new(0);

/// Triggers `vmm_msgq_srv_settle` once inside `vmm_nt_msgq_detach`'s `drop_gone` (after its first
/// `begin_carry`, before the hand-over loop empties `held`).
unsafe extern "C" fn settle_during_detach_check(filter: u32, win: u32) -> u32 {
    let tag = DETACH_SETTLE_IDX.swap(0, Ordering::Relaxed);
    if tag != 0 {
        let idx = tag - 1;
        // SAFETY: the test holds SERIAL and the live object, outside every lock.
        unsafe {
            srv::vmm_msgq_srv_posted(world(), idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(world(), idx, QS_POST), 0);
        }
    }
    // SAFETY: a plain function.
    unsafe { tree(filter, win) }
}

/// A server settle that carries bits after `vmm_nt_msgq_detach`'s initial `begin_carry` (while the
/// deque still holds live posts) must be picked up by the post-loop `take_carry` instead of being
/// stranded.
#[test]
fn detach_picks_up_bits_carried_during_handover() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let s = world();
        assert_eq!(post(b.tid, 20, WM_USER, 1), 1);
        begin(QS_POST);
        assert!(peek(30, WM_APP, WM_APP).is_none());
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(s, b.idx, 1) };
        DETACH_SETTLE_IDX.store(b.idx + 1, Ordering::Relaxed);
        keep_check(settle_during_detach_check);
        let mut out = [Msg::default(); 4];
        let (n, _, changed) = detach(&mut out);
        keep_check(tree);
        assert_eq!(DETACH_SETTLE_IDX.load(Ordering::Relaxed), 0);
        assert_eq!((n, changed), (1, QS_POST));
    });
}

/// M1: `vmm_nt_msgq_detach` keeps `held == n` while `n` messages are in flight to the server, so
/// a `srv_settle` in the IPC gap between `vmm_nt_msgq_detach` and `REQ_vmm_msgq_detach` carries
/// its `QS_POST` bits instead of clearing them, and `vmm_msgq_srv_detach_changed` folds them in
/// and clears `held`.
#[test]
fn detach_gap_settle_keeps_post_changed_bits() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let s = world();
        let (a, _, r#gen) = lookup(b.tid).unwrap();
        keep_check(tree);
        assert_eq!(post(b.tid, 20, WM_USER, 1), 1);
        begin(QS_POST);
        assert!(peek(30, WM_APP, WM_APP).is_none());
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(s, b.idx, 1) };

        let mut out = [Msg::default(); 4];
        let (n, _, owner_changed) = detach(&mut out);
        assert_eq!((n, owner_changed), (1, 0));

        // IPC gap: server list empties before REQ_vmm_msgq_detach arrives.
        // SAFETY: the live object.
        let final_changed = unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
            srv::vmm_msgq_srv_detach_changed(s, b.idx, owner_changed, n as u32, 0)
        };
        assert_eq!(final_changed, QS_POST);
        assert!(!a.local_posts(r#gen), "detach handler cleared held");
    });
}

/// Pre-existing detach race: `vmm_nt_msgq_detach` returns `n == 0` with `QS_POST` kept because
/// `srv_posted > 0`, then the server list empties before `REQ_vmm_msgq_detach` arrives.
/// `vmm_msgq_srv_detach_changed` clears `QS_POST` when `list_empty != 0` while preserving `QS_TIMER`.
#[test]
fn detach_clears_stale_post_bits_when_server_emptied() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let s = world();
        keep_check(tree);
        assert_eq!(post(b.tid, 66, WM_USER, 1), 1);
        // SAFETY: the live object.
        unsafe { srv::vmm_msgq_srv_posted(s, b.idx, 1) };
        let mut out = [Msg::default(); 4];
        let (n, _, owner_changed) = detach(&mut out);
        assert_eq!((n, owner_changed), (0, QS_POST));

        // Server empties before REQ_vmm_msgq_detach runs -> list_empty == 1.
        // SAFETY: the live object.
        unsafe {
            srv::vmm_msgq_srv_posted(s, b.idx, 0);
            assert_eq!(srv::vmm_msgq_srv_settle(s, b.idx, QS_POST), 0);
            assert_eq!(
                srv::vmm_msgq_srv_detach_changed(s, b.idx, owner_changed, 0, 1),
                0
            );
            assert_eq!(
                srv::vmm_msgq_srv_detach_changed(s, b.idx, QS_POST | QS_TIMER, 0, 1),
                QS_TIMER
            );
            assert_eq!(
                srv::vmm_msgq_srv_detach_changed(core::ptr::null_mut(), b.idx, QS_POST, 0, 1),
                0
            );
            assert_eq!(
                srv::vmm_msgq_srv_detach_changed(s, 99_999, QS_POST, 0, 1),
                0
            );
        }
    });
}

/// L1 (§5d A9): `held` carries the generation, so a reaped owner stalled inside `drain`/`remove`
/// cannot zero or raise the next owner's `local_posts` / `server_pending`.
#[test]
fn held_generation_isolates_reaped_owner() {
    let b = Boxed::new();
    let a = b.get();
    let (old, new) = (GEN, GEN + 2);
    a.init(new, 100, 0, 0);
    a.set_held(old, 1);
    assert!(!a.local_posts(new), "stale set_held ignored on empty area");
    a.post(new, &m(WM_USER, 1), true).unwrap();
    let mut q = Deque::new();
    q.drain(a, new);
    assert!(a.local_posts(new));
    assert!(a.server_pending(new, QS_POST, 0));
    a.set_held(old, 0);
    assert!(
        a.local_posts(new),
        "stale owner zeroing held leaves next owner's count intact"
    );
    assert!(a.server_pending(new, QS_POST, 0));
    assert!(a.freeze_audit(new, new + 1));
    assert!(!a.local_posts(new));
    assert!(!a.local_posts(new + 1));
}

/// Case "0 0028005a809cca5464": the detach MWMO_WAITALL forces, with a post for a window that is
/// gone: nothing to hand over, and no changed bit (oracle 'det wait=258').
#[test]
fn detach_hands_over_no_gone_windows_post_and_no_changed_bit() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        keep_check(tree);
        post(b.tid, 66, WM_USER + 6, 3);
        let mut out = [Msg::default(); NODES];
        assert_eq!(detach(&mut out), (0, vec![], 0));
    });
}

#[test]
fn live_posts_still_signal_and_go_over() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        keep_check(tree);
        post(b.tid, 66, WM_USER, 1);
        post(b.tid, 20, WM_USER, 2);
        post(b.tid, 0, WM_USER, 3);
        assert_eq!(vmm_nt_msgq_signaled(0, QS_POST), 1);
        assert_eq!(vmm_nt_msgq_signaled(QS_POST, 0), 1);
        let mut out = [Msg::default(); NODES];
        let (n, t, changed) = detach(&mut out);
        assert_eq!(
            out[..n]
                .iter()
                .map(|m| (m.win, m.wparam))
                .collect::<Vec<_>>(),
            vec![(20, 2), (0, 3)]
        );
        assert!(t.is_empty());
        assert_eq!(changed, QS_POST, "the live posts' changed bits");
    });
}

#[test]
fn the_gone_check_runs_once_per_window_message_and_never_on_an_empty_queue() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        keep_check(counted);
        let at = CHECKS.load(Ordering::Relaxed);
        assert_eq!(vmm_nt_msgq_signaled(QS_POST, QS_POST), 0);
        assert_eq!(CHECKS.load(Ordering::Relaxed) - at, 0, "empty queue");
        post(b.tid, 0, WM_USER, 1);
        post(b.tid, 20, WM_USER, 2);
        assert_eq!(vmm_nt_msgq_signaled(0x0001, 0x0001), 0);
        assert_eq!(
            CHECKS.load(Ordering::Relaxed) - at,
            0,
            "masks without posts"
        );
        assert_eq!(vmm_nt_msgq_signaled(QS_POST, 0), 1);
        assert_eq!(
            CHECKS.load(Ordering::Relaxed) - at,
            1,
            "one window message, one thread message"
        );
        let w = WaitFor {
            wake_mask: QS_POST,
            changed_mask: 0,
            planned: u64::MAX,
        };
        assert!(w.wanted());
        assert_eq!(
            CHECKS.load(Ordering::Relaxed) - at,
            1,
            "the sleep loop's look calls nothing"
        );
        keep_check(tree);
    });
}

// ---------------------------------------------------------------- diff-fuzz msgq seed 4

const WM_PAINT: u32 = 0x000f;
const WM_APP: u32 = 0x8000;
const QS_POSTMESSAGE: u32 = 0x0008;
const QS_ALLPOSTMESSAGE: u32 = 0x0100;
const QS_ALLEVENTS: u32 = 0x04bf;
/// win32u's peek_message clear bits for a filter with QS_POSTMESSAGE whose range is not 0..~0.
const PEEK_CLEAR: u32 = QS_POSTMESSAGE | 0x0080 | QS_TIMER;

/// Regress 6 (13 bytes): PostMessage(w0, WM_APP+2) and DestroyWindow(w0) with its child;
/// PostThreadMessage(me, WM_PAINT); PeekMessage(the dead child, 0..0xffff, PM_NOREMOVE);
/// GetQueueStatus(QS_POSTMESSAGE) twice. The server's get_message fails a gone filter window with
/// ERROR_INVALID_WINDOW_HANDLE before it clears any changed bit: oracle 80008, then 80000.
#[test]
fn a_peek_filtered_on_a_gone_window_clears_no_changed_bit() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        post(b.tid, 66, WM_APP + 2, 1);
        post(b.tid, 0, WM_PAINT, 2);
        begin(PEEK_CLEAR);
        assert!(peek(66, 0, 0xffff).is_none());
        assert_eq!(
            bits(QS_POSTMESSAGE),
            (QS_POST, QS_POST),
            "the thread WM_PAINT is new"
        );
        assert_eq!(bits(QS_POSTMESSAGE), (QS_POST, QS_ALLPOSTMESSAGE));
        // a live filter that matches nothing clears, as the server does
        post(b.tid, 0, WM_PAINT, 3);
        begin(PEEK_CLEAR);
        assert!(peek(20, 0, 0xffff).is_none());
        assert_eq!(bits(0), (QS_POST, QS_ALLPOSTMESSAGE));
    });
}

/// Regress 5's tail: a thread WM_NULL and a WM_APP for a live window, then PeekMessage(the dead
/// child, WM_APP..0, PM_NOREMOVE) and GetQueueStatus(QS_ALLEVENTS): oracle 80008.
#[test]
fn a_gone_filter_window_keeps_the_bits_whatever_the_range() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        post(b.tid, 0, 0, 10);
        post(b.tid, 20, WM_APP, 11);
        begin(PEEK_CLEAR);
        assert!(peek(66, WM_APP, 0).is_none());
        let (w, c) = bits(QS_ALLEVENTS);
        assert_eq!(
            (w & QS_ALLEVENTS, c & QS_ALLEVENTS),
            (QS_POSTMESSAGE, QS_POSTMESSAGE)
        );
        assert_eq!(
            take(0, 0, u32::MAX),
            Some(10),
            "and nothing was taken or dropped"
        );
        assert_eq!(take(0, 0, u32::MAX), Some(11));
    });
}

/// The same rule for a local timer's changed bit, which peek_begin clears with QS_TIMER.
#[test]
fn a_gone_filter_window_keeps_the_timer_bit() {
    on_a_thread(|| {
        let _s = serial();
        let _b = bind();
        set_timer(20, 1, 1);
        std::thread::sleep(Duration::from_millis(3));
        begin(PEEK_CLEAR);
        assert!(peek(66, 0, u32::MAX).is_none());
        assert_eq!(bits(0), (QS_TIMER, QS_TIMER));
        begin(PEEK_CLEAR);
        assert!(peek(30, 0, 0).is_none());
        assert_eq!(bits(0), (QS_TIMER, 0), "a live filter clears it");
    });
}

/// A KillTimer from another thread between peek_begin and a peek on a gone window leaves no
/// expired timer: QS_TIMER does not come back. With a timer still expired it does.
#[test]
fn a_gone_filter_window_gives_the_timer_bit_back_only_while_a_timer_is_expired() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        let tid = b.tid;
        let kill = move |id| {
            std::thread::spawn(move || vmm_nt_msgq_kill_timer(tid, 20, WM_TIMER, id))
                .join()
                .unwrap()
        };
        set_timer(20, 1, 1);
        std::thread::sleep(Duration::from_millis(3));
        begin(PEEK_CLEAR);
        assert_eq!(kill(1), 1);
        assert!(peek(66, 0, u32::MAX).is_none());
        assert_eq!(bits(0), (0, 0), "the timer is dead");
        set_timer(20, 2, 1);
        set_timer(20, 3, 600_000);
        std::thread::sleep(Duration::from_millis(3));
        begin(PEEK_CLEAR);
        assert_eq!(kill(3), 1);
        assert!(peek(66, 0, u32::MAX).is_none());
        assert_eq!(bits(0), (QS_TIMER, QS_TIMER), "timer 2 is still expired");
    });
}

/// The full range 0..~0: win32u's clear bits carry QS_ALLPOSTMESSAGE too, and a gone filter window
/// gives it back.
#[test]
fn a_gone_filter_window_gives_allpost_back_for_the_full_range() {
    on_a_thread(|| {
        let _s = serial();
        let b = bind();
        post(b.tid, 0, WM_PAINT, 1);
        begin(PEEK_CLEAR | QS_ALLPOSTMESSAGE);
        assert!(peek(66, 0, u32::MAX).is_none());
        assert_eq!(bits(0), (QS_POST, QS_POST));
        begin(PEEK_CLEAR | QS_ALLPOSTMESSAGE);
        assert!(peek(20, 0, u32::MAX).is_none());
        assert_eq!(bits(0), (QS_POST, 0), "a live filter clears both");
    });
}
