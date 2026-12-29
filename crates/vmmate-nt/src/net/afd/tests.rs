// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! net/afd.rs: layout, the decision function against an independent model, slot lifetime and
//! generations, the publish model (random state changes: the process's answer always equals a
//! recompute of the server's state), the side table's ask/close race, reconciliation, and a
//! two-thread stress of publish against the process's check.

use super::*;
use core::sync::atomic::AtomicU64;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A shared anonymous mapping standing in for the shm object (both sides map the same pages).
fn shared_map() -> *mut u8 {
    // SAFETY: plain anonymous shared mapping of SIZE bytes.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    p.cast()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// The plan's §4a list, written as a list (not the cascade fast_flags uses).
fn model_fast(state: u32, on: bool) -> bool {
    let conds = [
        on,
        state & st::UNINIT == 0,
        state & (st::DGRAM | st::STREAM) != 0,
        state & st::ICMP == 0,
        state & st::NONBLOCKING != 0,
        state & st::MASK == 0,
        state & st::READQ == 0,
        state & st::POLL == 0,
        state & st::RD_SHUT == 0,
        state & st::RESET == 0,
        !(state & st::STREAM != 0 && state & st::NEVER_CONN != 0),
        state & st::OOB == 0,
        state & st::COMPLETION == 0,
    ];
    conds.iter().all(|&c| c)
}

#[test]
fn layout() {
    assert_eq!(SIZE, 32768);
    assert_eq!(WORDS_OFF % 128, 0);
    assert_eq!(READS_OFF % 128, 0);
    // server-written words and process-written counters never share a 128-byte line
    assert!(WORDS_OFF + 4 * CAP as usize <= READS_OFF);
    assert!(READS_OFF + 4 * CAP as usize <= SIZE);
    const { assert!(CAP < 4096, "the side table keeps 12 slot bits") };
    const { assert!(core::mem::size_of::<AfdSrv>() <= SRV_BYTES) };
    assert_eq!(SRV_BYTES % PAGE, 0);
}

#[test]
fn fast_flags_matches_the_model_for_every_state() {
    for state in 0..(st::UNINIT << 1) {
        for on in [false, true] {
            let f = fast_flags(state, on);
            assert_eq!(
                f & F_FAST != 0,
                model_fast(state, on),
                "state {state:#x} on {on}"
            );
            assert_eq!(f & F_SEND_FAST, 0);
            if f & F_FAST == 0 {
                let r = f >> REASON_SHIFT;
                assert!((1..=11).contains(&r), "state {state:#x}: reason {r}");
            } else {
                // streams also carry F_STREAM (an empty read goes to the server)
                let want = if state & st::STREAM != 0 {
                    F_FAST | F_STREAM
                } else {
                    F_FAST
                };
                assert_eq!(f, want, "state {state:#x}");
            }
        }
    }
    // a datagram socket's write queue does not matter for receives
    assert_eq!(
        fast_flags(st::DGRAM | st::NONBLOCKING | st::WRITEQ, true),
        F_FAST
    );
    // never-connected matters for streams only
    assert_eq!(
        fast_flags(st::DGRAM | st::NONBLOCKING | st::NEVER_CONN, true),
        F_FAST
    );
    assert_eq!(
        fast_flags(st::STREAM | st::NONBLOCKING | st::NEVER_CONN, true) >> REASON_SHIFT,
        reason::NOTCONN
    );
}

#[test]
fn generations_never_zero_and_wrap() {
    assert_eq!(next_gen(0), 1);
    assert_eq!(next_gen(GEN_MASK), 1);
    assert_eq!(next_gen(GEN_MASK - 1), GEN_MASK);
    assert_eq!(word(GEN_MASK, 0xff) >> GEN_SHIFT, GEN_MASK);
}

#[test]
fn slots_allocate_release_and_change_generation() {
    let map = shared_map();
    // SAFETY: a fresh mapping of SIZE bytes.
    let t = unsafe { vmm_afd_srv_new(map) };
    assert!(!t.is_null());
    // SAFETY: header written by srv_new.
    assert_eq!(unsafe { *(map as *const u32) }, MAGIC);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let s = unsafe { &mut *t };
    let (a, ga) = s.alloc().unwrap();
    let (b, _) = s.alloc().unwrap();
    assert_ne!(a, b);
    s.publish(a, F_FAST);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let w = |slot: u32| unsafe {
        (*(map.add(WORDS_OFF) as *const AtomicU32).add(slot as usize)).load(Ordering::Acquire)
    };
    assert_eq!(w(a), word(ga, F_FAST));
    s.release(a);
    assert_ne!(
        w(a) >> GEN_SHIFT,
        ga,
        "a released slot's word changes generation"
    );
    assert_eq!(w(a) & F_FAST, 0);
    s.release(a); // twice: no effect on the count
    s.publish(a, F_FAST); // a free slot is never published fast
    assert_eq!(w(a) & F_FAST, 0);
    let (a2, ga2) = s.alloc().unwrap();
    assert_eq!(a2, a, "the lowest free slot is reused");
    assert_ne!(ga2, ga);
    // fill the table
    let mut n = 2;
    while s.alloc().is_some() {
        n += 1;
    }
    assert_eq!(n, CAP);
    s.release(CAP); // out of range: ignored
    s.release(7);
    assert_eq!(s.alloc().unwrap().0, 7);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    unsafe {
        vmm_afd_srv_ref(t);
        vmm_afd_srv_unref(t);
        vmm_afd_srv_unref(t);
    }
}

#[test]
fn side_entries_pack_and_unpack() {
    let v = side::pack(CAP - 1, GEN_MASK, Some(0x12_3456));
    assert_eq!(side::unpack(v), (CAP - 1, GEN_MASK, Some(0x12_3456)));
    let v = side::pack(3, 9, None);
    assert_eq!(side::unpack(v), (3, 9, None));
    assert_eq!(v & (side::PENDING | side::NONE), 0);
}

#[test]
fn decide_covers_every_slow_answer() {
    let e = side::pack(5, 77, None);
    assert_eq!(decide(e, None, Some(word(77, F_FAST)), 0), Ok(5));
    assert_eq!(
        decide(e, None, Some(word(77, F_FAST)), arg::APC)
            .unwrap_err()
            .0,
        slow::ARGS
    );
    assert_eq!(decide(0, None, None, 0).unwrap_err().0, slow::NO_SLOT);
    assert_eq!(
        decide(side::NONE, None, None, 0).unwrap_err().0,
        slow::NO_SLOT
    );
    assert_eq!(
        decide(e, None, Some(word(78, F_FAST)), 0).unwrap_err().0,
        slow::GEN
    );
    assert_eq!(
        decide(e, None, Some(word(77, reason::MASK << REASON_SHIFT)), 0).unwrap_err(),
        (slow::WORD, reason::MASK)
    );
    let c = side::pack(5, 77, Some(4));
    assert_eq!(decide(c, Some(4), Some(word(77, F_FAST)), 0), Ok(5));
    assert_eq!(
        decide(c, Some(5), Some(word(77, F_FAST)), 0).unwrap_err().0,
        slow::NO_SLOT
    );
    assert_eq!(
        decide(c, None, Some(word(77, F_FAST)), 0).unwrap_err().0,
        slow::NO_SLOT
    );
}

/// The publish model: sockets with random state changes; after each change the server publishes
/// the recomputed word, and the process's decision for each socket's handle equals the model's.
#[test]
fn publish_model_process_answer_equals_recompute() {
    let _g = lock();
    test_mode(MODE_ON);
    let map = shared_map();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let t = unsafe { vmm_afd_srv_new(map) };
    assert_eq!(vmm_nt_afd_table_begin(), 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    assert_eq!(unsafe { vmm_nt_afd_table_end(map) }, 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let s = unsafe { &mut *t };
    const N: usize = 24;
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    // (handle, slot or none, state)
    let mut socks: Vec<(u32, Option<u32>, u32)> = (0..N)
        .map(|i| (0x1000 + 4 * i as u32, None, st::DGRAM | st::NONBLOCKING))
        .collect();
    let on = true;
    for step in 0..20_000 {
        let i = (rng.next() % N as u64) as usize;
        let op = rng.next() % 10;
        let (h, slot, state) = &mut socks[i];
        match op {
            // a state bit flips
            0..=5 => *state ^= 1 << (rng.next() % 14),
            // the process asks for a slot (the first slow recv)
            6 if slot.is_none() => {
                let tok = vmm_nt_afd_slot_begin(*h);
                if tok != 0 {
                    let (sl, g) = s.alloc().map_or((-1, 0), |(a, g)| (a as i32, g));
                    if sl >= 0 {
                        *slot = Some(sl as u32);
                        s.publish(sl as u32, fast_flags(*state, on));
                    }
                    vmm_nt_afd_slot_end(*h, tok, sl, g);
                }
            }
            // the socket dies (its last handle closes): slot freed, the process forgets
            7 => {
                if let Some(sl) = slot.take() {
                    s.release(sl);
                }
                vmm_nt_afd_forget(*h);
            }
            // the handle closes but the socket lives on elsewhere: the process forgets only
            8 => vmm_nt_afd_forget(*h),
            _ => {}
        }
        if let Some(sl) = *slot {
            s.publish(sl, fast_flags(*state, on));
        }
        for (h, slot, state) in &socks {
            let r = vmm_nt_afd_recv_check(*h, 0);
            let cached = crate::obj::index_of(*h)
                .and_then(|i| side::entry(i, false))
                .is_some_and(|e| e.load(Ordering::Relaxed) & side::VALID != 0);
            let want = slot.is_some() && cached && model_fast(*state, on);
            assert_eq!(
                r >= 0,
                want,
                "step {step}: handle {h:#x} state {state:#x} slot {slot:?} cached {cached} -> {r}"
            );
            if r >= 0 {
                assert_eq!(Some(r as u32), *slot);
            }
        }
    }
    test_detach();
    for (h, _, _) in &socks {
        vmm_nt_afd_forget(*h);
    }
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    unsafe { vmm_afd_srv_unref(t) };
}

#[test]
fn a_close_during_the_ask_drops_the_answer() {
    let _g = lock();
    test_mode(MODE_ON);
    let map = shared_map();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let t = unsafe { vmm_afd_srv_new(map) };
    assert_eq!(vmm_nt_afd_table_begin(), 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    assert_eq!(unsafe { vmm_nt_afd_table_end(map) }, 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let s = unsafe { &mut *t };
    let h = 0x2000;
    let tok = vmm_nt_afd_slot_begin(h);
    assert_ne!(tok, 0);
    assert_eq!(vmm_nt_afd_slot_begin(h), 0, "one ask per handle at a time");
    let (sl, g) = s.alloc().unwrap();
    s.publish(sl, F_FAST);
    vmm_nt_afd_forget(h); // closed while the request was in flight
    vmm_nt_afd_slot_end(h, tok, sl as i32, g);
    assert_eq!(vmm_nt_afd_recv_check(h, 0), slow::NO_SLOT);
    // a refused ask is remembered until the handle closes
    let tok = vmm_nt_afd_slot_begin(h);
    vmm_nt_afd_slot_end(h, tok, -1, 0);
    assert_eq!(vmm_nt_afd_slot_begin(h), 0);
    vmm_nt_afd_forget(h);
    let tok = vmm_nt_afd_slot_begin(h);
    assert_ne!(tok, 0);
    vmm_nt_afd_slot_end(h, tok, sl as i32, g);
    assert_eq!(vmm_nt_afd_recv_check(h, 0), sl as i32);
    assert_eq!(vmm_nt_afd_recv_check(h, arg::NOT_SYNC_EVENT), slow::ARGS);
    // the socket dies: the generation moves, the cached one no longer matches
    s.release(sl);
    assert_eq!(vmm_nt_afd_recv_check(h, 0), slow::GEN);
    vmm_nt_afd_forget(h);
    test_detach();
    assert_eq!(vmm_nt_afd_slot_begin(h), 0, "no table: never ask");
    assert_eq!(vmm_nt_afd_recv_check(h, 0), slow::NO_TABLE);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    unsafe { vmm_afd_srv_unref(t) };
}

#[test]
fn a_bad_header_never_attaches() {
    let _g = lock();
    test_mode(MODE_ON);
    let map = shared_map();
    assert_eq!(vmm_nt_afd_table_begin(), 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    assert_eq!(unsafe { vmm_nt_afd_table_end(map) }, 0, "no magic");
    assert_eq!(vmm_nt_afd_table_begin(), -1, "failed for good");
    test_detach();
    assert_eq!(vmm_nt_afd_table_begin(), 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    assert_eq!(unsafe { vmm_nt_afd_table_end(core::ptr::null_mut()) }, 0);
    test_detach();
    // SAFETY: our own mapping.
    unsafe { libc::munmap(map.cast(), SIZE) };
}

#[test]
fn fast_reads_reconcile_on_the_next_server_look() {
    let _g = lock();
    test_mode(MODE_ON);
    let map = shared_map();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let t = unsafe { vmm_afd_srv_new(map) };
    assert_eq!(vmm_nt_afd_table_begin(), 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    assert_eq!(unsafe { vmm_nt_afd_table_end(map) }, 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let s = unsafe { &mut *t };
    let (sl, _) = s.alloc().unwrap();
    assert!(!s.reads_moved(sl));
    vmm_nt_afd_recv_begin(sl);
    assert!(s.reads_moved(sl));
    assert!(!s.reads_moved(sl), "seen once");
    // a reused slot starts from what the process last wrote there
    for _ in 0..3 {
        vmm_nt_afd_recv_begin(sl);
    }
    s.release(sl);
    let (sl2, _) = s.alloc().unwrap();
    assert_eq!(sl2, sl);
    assert!(!s.reads_moved(sl2));
    // out of range indexes are ignored on both sides
    vmm_nt_afd_recv_begin(CAP);
    assert!(!s.reads_moved(CAP));
    test_detach();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    unsafe { vmm_afd_srv_unref(t) };
}

/// Two threads: the server flips one socket between fast and slow states, publishing each, and
/// counts the reads it sees; the process checks and, when fast, bumps the counter. Every bump is
/// seen by the server (no lost reconciliation), and a check never answers fast for a generation
/// the server has released.
#[test]
fn stress_publish_against_check() {
    let _g = lock();
    test_mode(MODE_ON);
    let map = shared_map();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let t = unsafe { vmm_afd_srv_new(map) };
    assert_eq!(vmm_nt_afd_table_begin(), 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    assert_eq!(unsafe { vmm_nt_afd_table_end(map) }, 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let s = unsafe { &mut *t };
    let h = 0x3000;
    let (sl, g) = s.alloc().unwrap();
    let tok = vmm_nt_afd_slot_begin(h);
    vmm_nt_afd_slot_end(h, tok, sl as i32, g);
    s.publish(sl, F_FAST);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let bumps = std::sync::Arc::new(AtomicU64::new(0));
    let (st2, b2) = (stop.clone(), bumps.clone());
    let client = std::thread::spawn(move || {
        let mut n = 0u64;
        while !st2.load(Ordering::Relaxed) {
            if vmm_nt_afd_recv_check(h, 0) >= 0 {
                vmm_nt_afd_recv_begin(sl);
                n += 1;
            }
        }
        b2.store(n, Ordering::Release);
    });
    let mut moved = 0u64;
    let srv = s as *mut AfdSrv as usize;
    for i in 0..200_000u32 {
        // SAFETY: only this thread touches the server state.
        let s = unsafe { &mut *(srv as *mut AfdSrv) };
        s.publish(
            sl,
            if i % 3 == 0 {
                reason::MASK << REASON_SHIFT
            } else {
                F_FAST
            },
        );
        if s.reads_moved(sl) {
            moved += 1;
        }
    }
    stop.store(true, Ordering::Relaxed);
    client.join().unwrap();
    let n = bumps.load(Ordering::Acquire);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let s = unsafe { &mut *(srv as *mut AfdSrv) };
    let last = s.reads_moved(sl);
    // the final value is always seen: either a look during the run saw the last bump or this one does
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let v = unsafe {
        (*(map.add(READS_OFF) as *const AtomicU32).add(sl as usize)).load(Ordering::Acquire)
    };
    assert_eq!(v as u64, n, "every bump landed");
    assert!(n == 0 || moved > 0 || last);
    // released: the cached generation is dead even if a stale FAST word were left
    s.release(sl);
    assert_eq!(vmm_nt_afd_recv_check(h, 0), slow::GEN);
    vmm_nt_afd_forget(h);
    test_detach();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    unsafe { vmm_afd_srv_unref(t) };
}

/// M0 (d) microbench: an empty non-blocking recvmsg (EAGAIN) on an AF_UNIX datagram socket, the
/// namespace's socket type: the whole cost of the fast path's empty poll. Run with
/// `cargo test -p vmmate-nt --lib afd::tests::bench -- --ignored --nocapture`.
#[test]
#[ignore]
fn bench_empty_unix_dgram_recvmsg() {
    let mut sv = [0i32; 2];
    // SAFETY: plain libc calls on our own descriptors.
    unsafe {
        assert_eq!(
            libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, sv.as_mut_ptr()),
            0
        );
        let fl = libc::fcntl(sv[0], libc::F_GETFL);
        libc::fcntl(sv[0], libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    let mut buf = [0u8; 2048];
    let n = 1_000_000;
    let t0 = std::time::Instant::now();
    for _ in 0..n {
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        // SAFETY: a zeroed msghdr with one iovec on our buffer.
        let mut hdr: libc::msghdr = unsafe { core::mem::zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        // SAFETY: as above.
        let r = unsafe { libc::recvmsg(sv[0], &mut hdr, 0) };
        assert!(r < 0);
    }
    let ns = t0.elapsed().as_nanos() as f64 / n as f64;
    println!("BENCH afd empty AF_UNIX dgram recvmsg (EAGAIN): {ns:.0} ns/call");
    // and the process side's own decision (table, side table, word)
    let _g = lock();
    test_mode(MODE_ON);
    let map = shared_map();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let t = unsafe { vmm_afd_srv_new(map) };
    assert_eq!(vmm_nt_afd_table_begin(), 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    assert_eq!(unsafe { vmm_nt_afd_table_end(map) }, 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let s = unsafe { &mut *t };
    let (sl, g) = s.alloc().unwrap();
    let h = 0x4000;
    let tok = vmm_nt_afd_slot_begin(h);
    vmm_nt_afd_slot_end(h, tok, sl as i32, g);
    s.publish(sl, F_FAST);
    let t0 = std::time::Instant::now();
    for _ in 0..n {
        assert!(vmm_nt_afd_recv_check(h, 0) >= 0);
        vmm_nt_afd_recv_begin(sl);
    }
    let ns = t0.elapsed().as_nanos() as f64 / n as f64;
    println!("BENCH afd fast decision + counter: {ns:.1} ns/call");
    vmm_nt_afd_forget(h);
    test_detach();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    unsafe {
        vmm_afd_srv_unref(t);
        libc::close(sv[0]);
        libc::close(sv[1]);
    }
}

/// The exit line (`VMMATE_NT_AFD_STATS=1`) prints qstat's totals: every AFD count must land there
/// (the first lane engine printed an empty line because the counts went to a second table).
#[test]
fn counts_reach_the_exit_line_totals() {
    let k = pseudo::AFD_FAST_RECV;
    let before = crate::qstat::total(k);
    count(k);
    count(k);
    assert!(crate::qstat::total(k) >= before + 2);
    assert_eq!(total(k), crate::qstat::total(k));
}

/// An empty read on a stream socket is redone through the server (F_STREAM); on a datagram
/// socket it is answered in the process; data reads are fast on both.
#[test]
fn stream_eagain_goes_to_the_server() {
    let _g = lock();
    test_detach();
    test_mode(MODE_ON);
    let map = shared_map();
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let t = unsafe { vmm_afd_srv_new(map) };
    assert_eq!(vmm_nt_afd_table_begin(), 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    assert_eq!(unsafe { vmm_nt_afd_table_end(map) }, 1);
    // SAFETY: the test owns this mapping/table (made above, live until the end of the test).
    let s = unsafe { &mut *t };
    let (stream, _) = s.alloc().unwrap();
    let (dgram, _) = s.alloc().unwrap();
    s.publish(stream, fast_flags(st::STREAM | st::NONBLOCKING, true));
    s.publish(dgram, fast_flags(st::DGRAM | st::NONBLOCKING, true));
    let eagain = STATUS_DEVICE_NOT_READY;
    let st0 = total(pseudo::AFD_FAST_EAGAIN_STREAM);
    let dg0 = total(pseudo::AFD_FAST_EAGAIN);
    assert_eq!(vmm_nt_afd_recv_end(stream, eagain), 1);
    assert_eq!(vmm_nt_afd_recv_end(dgram, eagain), 0);
    assert_eq!(vmm_nt_afd_recv_end(stream, 0), 0);
    assert_eq!(vmm_nt_afd_recv_end(dgram, 0), 0);
    assert!(total(pseudo::AFD_FAST_EAGAIN_STREAM) > st0);
    assert!(total(pseudo::AFD_FAST_EAGAIN) > dg0);
    test_detach();
    // SAFETY: the test's only reference.
    unsafe { vmm_afd_srv_unref(t) };
}
