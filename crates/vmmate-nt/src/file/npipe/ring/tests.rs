// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Both sides of the pipe ring in one process: a heap block stands in for the shm object, the
//! "server" is whoever calls the srv_* functions (as sync/cring.rs's tests).

use super::*;
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

struct Map {
    p: *mut u8,
    len: usize,
}
// SAFETY: a test allocation used through the ring's atomics only
unsafe impl Send for Map {}
// SAFETY: as Send: shared only through atomics and the ring protocol
unsafe impl Sync for Map {}
impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: the allocation map() made with this layout
        unsafe { dealloc(self.p, Layout::from_size_align(self.len, PAGE).unwrap()) }
    }
}

fn map(cap: u32) -> Arc<Map> {
    let len = size(cap);
    // SAFETY: a non-zero, page-aligned layout
    let p = unsafe { alloc_zeroed(Layout::from_size_align(len, PAGE).unwrap()) };
    // SAFETY: a fresh zeroed allocation of size(cap) bytes, not shared yet
    unsafe { srv_init(p, cap, [0x20, 0x20], [cap, cap], 7) };
    Arc::new(Map { p, len })
}

fn ring(m: &Map) -> Ring {
    // SAFETY: the test mapping is m.len bytes and outlives the Ring's uses
    unsafe { Ring::from_raw(m.p, m.len) }.expect("a valid ring")
}

fn srv(m: &Map, cap: u32) -> Srv {
    Srv {
        ring: m.p,
        cap,
        flags: 0,
    }
}

fn sleep(word: &AtomicU32, expect: u32, ns: u64) {
    let dl = crate::sync::os::now() + crate::sync::os::ticks_from_100ns(ns / 100 + 1);
    let _ = crate::sync::os::wait(word, expect, true, Some(dl));
}

fn now_ns() -> u64 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn yes(_: u32) -> bool {
    true
}
fn never() -> bool {
    false
}

fn waits() -> Waits<'static> {
    Waits {
        sleep: &sleep,
        now_ns: &now_ns,
        alive: &yes,
        cancel: &never,
        slice_ns: 50_000_000,
    }
}

const ME: u32 = 4242;

fn put_with(r: &Ring, end: usize, data: &[u8], w: &Waits) -> (usize, Stop) {
    let mut bounce = [0u8; 4096];
    if !r.lock_writer(end & 1, end, ME, 1, w) {
        return (0, Stop::Cancelled);
    }
    let res = write(
        r,
        end,
        data.len(),
        &mut |off, buf| buf.copy_from_slice(&data[off..off + buf.len()]),
        &mut bounce,
        w,
    );
    r.unlock_writer(end & 1);
    res
}

fn put_all(r: &Ring, end: usize, data: &[u8]) -> (usize, Stop) {
    put_with(r, end, data, &waits())
}

fn get(r: &Ring, end: usize, len: usize, wait: bool) -> (Vec<u8>, Stop) {
    let mut v = Vec::new();
    let mut bounce = [0u8; 4096];
    let (n, s) = read(
        r,
        end,
        len,
        &mut |b| {
            v.extend_from_slice(b);
            true
        },
        &mut bounce,
        wait,
        &waits(),
    );
    assert_eq!(n, v.len());
    (v, s)
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn cap_is_a_power_of_two_within_bounds() {
    assert_eq!(cap_for(0, 0), CAP_MIN);
    assert_eq!(cap_for(4096, 4096), CAP_MIN);
    assert_eq!(cap_for(100_000, 10), 128 * 1024);
    assert_eq!(cap_for(u32::MAX, 0), CAP_MAX);
    assert_eq!(size(CAP_MIN), PAGE + 2 * CAP_MIN as usize);
}

#[test]
fn from_raw_checks_the_header_against_the_mapping() {
    let m = map(CAP_MIN);
    assert!(
        // SAFETY: the test mapping is m.len bytes, live for the test
        unsafe { Ring::from_raw(m.p, m.len - 1) }.is_none(),
        "longer than mapped"
    );
    let r = ring(&m);
    assert_eq!(r.cap(), CAP_MIN);
    assert_eq!(r.generation(), 7);
    assert_eq!(r.options(END_CLIENT), 0x20);
    r.u32at(H_CAP).store(CAP_MIN + 1, Ordering::Relaxed);
    assert!(
        // SAFETY: the test mapping is m.len bytes, live for the test
        unsafe { Ring::from_raw(m.p, m.len) }.is_none(),
        "not a power of two"
    );
    r.u32at(H_CAP).store(CAP_MAX * 2, Ordering::Relaxed);
    // SAFETY: the test mapping is m.len bytes, live for the test
    assert!(unsafe { Ring::from_raw(m.p, m.len) }.is_none());
    r.u32at(H_CAP).store(CAP_MIN, Ordering::Relaxed);
    r.u64at(H_MAGIC).store(0, Ordering::Relaxed);
    // SAFETY: the test mapping is m.len bytes, live for the test
    assert!(unsafe { Ring::from_raw(m.p, m.len) }.is_none(), "no magic");
}

#[test]
fn bytes_go_both_ways_and_wrap() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    let a = pattern(1000, 1);
    assert_eq!(put_all(&r, END_CLIENT, &a), (1000, Stop::Done));
    assert_eq!(r.avail(TO_SERVER), 1000);
    assert_eq!(r.avail(TO_CLIENT), 0);
    let (got, s) = get(&r, END_SERVER, 4000, false);
    assert_eq!((got, s), (a.clone(), Stop::Done));
    // walk the stream across the wrap several times, reads of odd sizes
    let mut want = Vec::new();
    let mut have = Vec::new();
    for i in 0..40 {
        let chunk = pattern(7_000 + i * 13, i as u8);
        assert_eq!(put_all(&r, END_SERVER, &chunk).1, Stop::Done);
        want.extend_from_slice(&chunk);
        while r.avail(TO_CLIENT) > 0 {
            let (g, s) = get(&r, END_CLIENT, 3_333, false);
            assert_eq!(s, Stop::Done);
            have.extend_from_slice(&g);
        }
    }
    assert_eq!(have, want);
}

#[test]
fn an_empty_read_returns_at_once_when_not_waiting_and_zero_lengths_succeed() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    assert_eq!(get(&r, END_CLIENT, 10, false), (vec![], Stop::Done));
    assert_eq!(put_all(&r, END_CLIENT, &[]), (0, Stop::Done));
    put_all(&r, END_SERVER, b"z");
    assert_eq!(
        get(&r, END_CLIENT, 0, true),
        (vec![], Stop::Done),
        "data there: 0 bytes at once"
    );
    assert_eq!(r.avail(TO_CLIENT), 1, "a zero-length read consumes nothing");
}

#[test]
fn a_zero_length_read_waits_for_data() {
    let m = map(CAP_MIN);
    let m2 = m.clone();
    let rd = std::thread::spawn(move || get(&ring(&m2), END_CLIENT, 0, true));
    std::thread::sleep(Duration::from_millis(30));
    assert!(
        !rd.is_finished(),
        "Wine pends a 0-byte read on an empty pipe"
    );
    put_all(&ring(&m), END_SERVER, b"x");
    assert_eq!(rd.join().unwrap(), (vec![], Stop::Done));
}

#[test]
fn a_peek_does_not_consume() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_SERVER, b"hello");
    let mut b = [0u8; 3];
    assert_eq!(r.take(TO_CLIENT, &mut b, true), Take::Got(3));
    assert_eq!(&b, b"hel");
    assert_eq!(r.avail(TO_CLIENT), 5);
    assert_eq!(get(&r, END_CLIENT, 10, false).0, b"hello");
}

#[test]
fn a_full_ring_blocks_the_writer_until_the_reader_drains_it() {
    let m = map(CAP_MIN);
    let total = CAP_MIN as usize * 5 + 77;
    let data = Arc::new(pattern(total, 9));
    let (m2, d2) = (m.clone(), data.clone());
    let wr = std::thread::spawn(move || put_all(&ring(&m2), END_CLIENT, &d2));
    let r = ring(&m);
    let mut have = Vec::new();
    while have.len() < total {
        let (g, s) = get(&r, END_SERVER, 10_000, true);
        assert_eq!(s, Stop::Done);
        have.extend_from_slice(&g);
    }
    assert_eq!(wr.join().unwrap(), (total, Stop::Done));
    assert_eq!(&have, &*data);
}

#[test]
fn ping_pong_loses_no_wake() {
    let m = map(CAP_MIN);
    const N: usize = 20_000;
    let m2 = m.clone();
    let echo = std::thread::spawn(move || {
        let r = ring(&m2);
        for _ in 0..N {
            let (g, s) = get(&r, END_SERVER, 1, true);
            assert_eq!(s, Stop::Done);
            assert_eq!(put_all(&r, END_SERVER, &g), (1, Stop::Done));
        }
    });
    let r = ring(&m);
    let t0 = Instant::now();
    for i in 0..N {
        assert_eq!(put_all(&r, END_CLIENT, &[i as u8]), (1, Stop::Done));
        let (g, s) = get(&r, END_CLIENT, 1, true);
        assert_eq!((g, s), (vec![i as u8], Stop::Done));
    }
    echo.join().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(60));
}

#[test]
fn concurrent_writers_never_interleave_inside_a_write() {
    let m = map(CAP_MIN);
    const W: usize = 4;
    const PER: usize = 200;
    const LEN: usize = 3_000;
    let mut th = Vec::new();
    for w in 0..W {
        let m2 = m.clone();
        th.push(std::thread::spawn(move || {
            let r = ring(&m2);
            for _ in 0..PER {
                assert_eq!(
                    put_all(&r, END_CLIENT, &[w as u8 + 1; LEN]),
                    (LEN, Stop::Done)
                );
            }
        }));
    }
    let r = ring(&m);
    let mut have = Vec::new();
    while have.len() < W * PER * LEN {
        have.extend_from_slice(&get(&r, END_SERVER, 9_999, true).0);
    }
    for t in th {
        t.join().unwrap();
    }
    for c in have.chunks(LEN) {
        assert!(c.iter().all(|b| *b == c[0]), "a write was split by another");
    }
}

#[test]
fn a_closed_writer_leaves_its_data_then_the_pipe_is_broken() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, b"last words");
    srv_end_closed(&srv(&m, CAP_MIN), END_CLIENT);
    assert!(r.active(), "a close is not a demotion");
    assert_eq!(
        get(&r, END_SERVER, 100, true),
        (b"last words".to_vec(), Stop::Done)
    );
    assert_eq!(get(&r, END_SERVER, 100, true), (vec![], Stop::PeerClosed));
    assert_eq!(
        put_all(&r, END_SERVER, b"x"),
        (0, Stop::PeerClosed),
        "STATUS_PIPE_CLOSING"
    );
}

#[test]
fn a_blocked_reader_wakes_when_the_writer_closes() {
    let m = map(CAP_MIN);
    let m2 = m.clone();
    let rd = std::thread::spawn(move || get(&ring(&m2), END_SERVER, 10, true));
    std::thread::sleep(Duration::from_millis(30));
    srv_end_closed(&srv(&m, CAP_MIN), END_CLIENT);
    assert_eq!(rd.join().unwrap(), (vec![], Stop::PeerClosed));
}

#[test]
fn a_blocked_writer_is_cut_when_the_reader_closes() {
    let m = map(CAP_MIN);
    let m2 = m.clone();
    let big = CAP_MIN as usize + 500;
    let wr = std::thread::spawn(move || put_all(&ring(&m2), END_CLIENT, &vec![1; big]));
    std::thread::sleep(Duration::from_millis(30));
    srv_end_closed(&srv(&m, CAP_MIN), END_SERVER);
    assert_eq!(wr.join().unwrap(), (CAP_MIN as usize, Stop::PeerClosed));
}

#[test]
fn a_disconnect_sends_everything_to_wine_and_drops_the_data() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, b"dropped");
    let mut s = srv(&m, CAP_MIN);
    srv_disconnect(&mut s);
    assert!(!r.active());
    assert!(!srv_owns_data(&s));
    assert_eq!(get(&r, END_SERVER, 10, true), (vec![], Stop::Gone));
    assert_eq!(put_all(&r, END_SERVER, b"x"), (0, Stop::Gone));
    let mut emitted = 0;
    srv_demote(&mut s, &mut |_, _, _| emitted += 1);
    assert_eq!(emitted, 0, "Wine dropped a disconnected pipe's data");
}

#[test]
fn a_demotion_hands_over_every_unread_byte_once_in_order() {
    let cap = CAP_MIN;
    let m = map(cap);
    let r = ring(&m);
    // wrap direction TO_CLIENT first so the hand-over comes in two slices
    put_all(&r, END_SERVER, &vec![0; cap as usize - 100]);
    while r.avail(TO_CLIENT) > 0 {
        get(&r, END_CLIENT, cap as usize, false);
    }
    let a = pattern(5_000, 3);
    let b = pattern(321, 4);
    put_all(&r, END_SERVER, &a);
    put_all(&r, END_CLIENT, &b);
    let mut s = srv(&m, cap);
    assert!(srv_owns_data(&s));
    let mut got = [Vec::new(), Vec::new()];
    let mut calls = 0;
    srv_demote(&mut s, &mut |d, x, y| {
        calls += 1;
        assert!(
            !y.is_empty() || d == TO_SERVER,
            "the wrapped direction comes in two slices"
        );
        got[d].extend_from_slice(x);
        got[d].extend_from_slice(y);
    });
    assert_eq!(calls, 2);
    assert_eq!(got[TO_CLIENT], a);
    assert_eq!(got[TO_SERVER], b);
    assert!(!srv_owns_data(&s));
    assert_eq!(get(&r, END_CLIENT, 10, true), (vec![], Stop::Gone));
    assert_eq!(put_all(&r, END_CLIENT, b"after"), (0, Stop::Gone));
    let mut again = 0;
    srv_demote(&mut s, &mut |_, _, _| again += 1);
    assert_eq!(again, 0, "idempotent");
}

#[test]
fn a_frozen_head_makes_a_racing_reader_drop_its_copy() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, b"abcdef");
    // a reader that copied before the freeze and publishes after it
    let mut buf = [0u8; 6];
    let (head, _, _) = r.indices(TO_SERVER).unwrap();
    r.copy_out(TO_SERVER, head, &mut buf);
    let mut s = srv(&m, CAP_MIN);
    let mut moved = Vec::new();
    srv_demote(&mut s, &mut |_, x, y| {
        moved.extend_from_slice(x);
        moved.extend_from_slice(y);
    });
    let hw = r.u64at(r.dir(TO_SERVER, C_HEAD));
    assert!(
        hw.compare_exchange(head, head + 6, Ordering::SeqCst, Ordering::SeqCst)
            .is_err(),
        "the reader's publish fails: the bytes are Wine's"
    );
    assert_eq!(moved, b"abcdef");
    // negative control: without the freeze the same publish succeeds and the bytes are seen twice
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, b"abcdef");
    let hw = r.u64at(r.dir(TO_SERVER, C_HEAD));
    assert!(
        hw.compare_exchange(0, 6, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    );
}

#[test]
fn a_demotion_racing_producers_and_consumers_keeps_one_owner_per_byte() {
    for round in 0..40u64 {
        let readers = 1 + (round % 2) as usize;
        let m = map(CAP_MIN);
        let total = 400_000;
        let data = Arc::new(pattern(total, round as u8));
        let (m2, d2) = (m.clone(), data.clone());
        let wr = std::thread::spawn(move || put_all(&ring(&m2), END_CLIENT, &d2));
        let mut rds = Vec::new();
        for _ in 0..readers {
            let m3 = m.clone();
            rds.push(std::thread::spawn(move || {
                let r = ring(&m3);
                let mut have = Vec::new();
                loop {
                    let mut bounce = [0u8; 4096];
                    let mut got = Vec::new();
                    let (_, s) = read(
                        &r,
                        END_SERVER,
                        1 + (have.len() % 5000),
                        &mut |b| {
                            got.extend_from_slice(b);
                            true
                        },
                        &mut bounce,
                        true,
                        &waits(),
                    );
                    // each read is tagged with its first byte's stream position below
                    have.push(got);
                    if s != Stop::Done {
                        return have;
                    }
                }
            }));
        }
        std::thread::sleep(Duration::from_micros(200 + round * 97));
        let mut s = srv(&m, CAP_MIN);
        let mut moved = Vec::new();
        srv_demote(&mut s, &mut |d, x, y| {
            assert_eq!(d, TO_SERVER);
            moved.extend_from_slice(x);
            moved.extend_from_slice(y);
        });
        let (published, ws) = wr.join().unwrap();
        if published < total {
            assert_eq!(ws, Stop::Gone);
        }
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        for rd in rds {
            chunks.extend(rd.join().unwrap().into_iter().filter(|c| !c.is_empty()));
        }
        // every byte read or handed over exactly once: the reads plus the hand-over are the
        // published prefix (as multisets of whole chunks: two readers interleave)
        let read_total: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(read_total + moved.len(), published, "round {round}");
        assert_eq!(
            &moved[..],
            &data[published - moved.len()..published],
            "round {round}"
        );
        if readers == 1 {
            // one reader: its reads are the stream's prefix, in order
            let all: Vec<u8> = chunks.concat();
            assert_eq!(&all[..], &data[..published - moved.len()], "round {round}");
        } else {
            // two readers interleave: the bytes read are the prefix as a multiset
            let mut want = [0usize; 256];
            let mut have = [0usize; 256];
            data[..published - moved.len()]
                .iter()
                .for_each(|b| want[*b as usize] += 1);
            chunks.iter().flatten().for_each(|b| have[*b as usize] += 1);
            assert_eq!(want, have, "round {round}");
        }
    }
}

#[test]
fn a_dead_writer_ticket_is_taken_over_a_live_one_never() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    r.u32at(r.dir(TO_SERVER, P_WLOCK))
        .store(31337, Ordering::SeqCst);
    let t = std::cell::Cell::new(0u64);
    let clock = || {
        t.set(t.get() + TAKEOVER_NS);
        t.get()
    };
    let w = Waits {
        sleep: &|_, _, _| {},
        now_ns: &clock,
        alive: &|pid| pid != 31337,
        cancel: &never,
        slice_ns: 1,
    };
    assert_eq!(put_with(&r, END_CLIENT, b"abc", &w), (3, Stop::Done));
    assert_eq!(r.u32at(r.dir(TO_SERVER, P_WLOCK)).load(Ordering::SeqCst), 0);
    r.u32at(r.dir(TO_SERVER, P_WLOCK))
        .store(555, Ordering::SeqCst);
    let calls = std::cell::Cell::new(0);
    let cancel = || {
        calls.set(calls.get() + 1);
        calls.get() > 5
    };
    let w = Waits {
        alive: &yes,
        cancel: &cancel,
        ..w
    };
    assert_eq!(put_with(&r, END_CLIENT, b"abc", &w), (0, Stop::Cancelled));
}

#[test]
fn a_thread_that_exits_gives_its_ticket_back() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    assert!(r.lock_writer(TO_SERVER, END_CLIENT, ME, 77, &waits()));
    assert_eq!(r.release_if_owner(ME, 78), 0, "another thread's");
    assert_eq!(r.release_if_owner(ME + 1, 77), 0, "another process's");
    assert_eq!(r.release_if_owner(ME, 77), 1);
    assert!(r.lock_writer(TO_SERVER, END_CLIENT, ME, 79, &waits()));
}

#[test]
fn a_write_completes_once_its_bytes_fit_the_quota() {
    let len = size(CAP_MIN);
    // SAFETY: a non-zero, page-aligned layout
    let p = unsafe { alloc_zeroed(Layout::from_size_align(len, PAGE).unwrap()) };
    // SAFETY: a fresh zeroed allocation of size(CAP_MIN) bytes, not shared yet
    unsafe { srv_init(p, CAP_MIN, [0x20, 0x20], [4096, 4096], 1) };
    let m = Arc::new(Map { p, len });
    let m2 = m.clone();
    let wr = std::thread::spawn(move || put_all(&ring(&m2), END_CLIENT, &[5; 10_000]));
    std::thread::sleep(Duration::from_millis(30));
    let r = ring(&m);
    assert_eq!(
        r.avail(TO_SERVER),
        10_000,
        "the bytes are in the ring at once"
    );
    assert!(
        !wr.is_finished(),
        "but the write waits: 10,000 unread > quota 4,096"
    );
    assert_eq!(get(&r, END_SERVER, 4_000, true).0.len(), 4_000);
    assert_eq!(get(&r, END_SERVER, 1_000, true).0.len(), 1_000);
    std::thread::sleep(Duration::from_millis(20));
    assert!(!wr.is_finished(), "5,000 unread");
    assert_eq!(get(&r, END_SERVER, 1_000, true).0.len(), 1_000);
    assert_eq!(wr.join().unwrap(), (10_000, Stop::Done));
}

#[test]
fn closing_ones_own_end_ends_a_blocked_read() {
    let m = map(CAP_MIN);
    let m2 = m.clone();
    let rd = std::thread::spawn(move || get(&ring(&m2), END_CLIENT, 10, true));
    std::thread::sleep(Duration::from_millis(30));
    srv_end_closed(&srv(&m, CAP_MIN), END_CLIENT);
    assert_eq!(rd.join().unwrap(), (vec![], Stop::Closed));
}

#[test]
fn impossible_indices_kill_the_ring() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    r.u64at(r.dir(TO_SERVER, C_HEAD))
        .store(10, Ordering::SeqCst);
    assert_eq!(put_all(&r, END_CLIENT, b"x"), (0, Stop::Gone));
    assert_ne!(r.state() & S_DEAD, 0);
    let m = map(CAP_MIN);
    let r = ring(&m);
    r.u64at(r.dir(TO_CLIENT, P_TAIL))
        .store(CAP_MIN as u64 + 1, Ordering::SeqCst);
    assert_eq!(get(&r, END_CLIENT, 10, true), (vec![], Stop::Gone));
    let mut s = srv(&m, CAP_MIN);
    assert!(srv_owns_data(&s), "the server still decides: it demotes");
    let mut n = 0;
    srv_demote(&mut s, &mut |_, x, y| n += x.len() + y.len());
    assert_eq!(n, 0, "nothing it cannot bound");
}

#[test]
fn the_server_trusts_its_own_capacity() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, &pattern(100, 5));
    r.u32at(H_CAP).store(CAP_MAX, Ordering::SeqCst);
    r.u64at(r.dir(TO_SERVER, P_TAIL))
        .store(CAP_MAX as u64, Ordering::SeqCst);
    let mut s = srv(&m, CAP_MIN);
    let mut n = 0;
    srv_demote(&mut s, &mut |_, x, y| n += x.len() + y.len());
    assert_eq!(n, 0, "out of the server's bounds: nothing read");
}

#[test]
fn flush_returns_once_the_peer_has_read_everything() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, &pattern(50_000, 1));
    let m2 = m.clone();
    let fl = std::thread::spawn(move || flush(&ring(&m2), END_CLIENT, &waits()));
    std::thread::sleep(Duration::from_millis(20));
    assert!(!fl.is_finished());
    let mut left = 50_000;
    while left > 0 {
        left -= get(&r, END_SERVER, 7_000, true).0.len();
    }
    assert_eq!(fl.join().unwrap(), Stop::Done);
    assert_eq!(
        flush(&r, END_SERVER, &waits()),
        Stop::Done,
        "nothing written"
    );
}

#[test]
fn a_writer_after_the_ring_left_waits_for_the_ticket_holder() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    assert!(
        r.wait_writer_idle(TO_SERVER, &waits()),
        "no holder: idle at once"
    );
    assert!(r.lock_writer(TO_SERVER, END_CLIENT, 77, 5, &waits()));
    let m2 = m.clone();
    let wt = std::thread::spawn(move || ring(&m2).wait_writer_idle(TO_SERVER, &waits()));
    std::thread::sleep(Duration::from_millis(30));
    assert!(!wt.is_finished(), "the holder still writes");
    r.unlock_writer(TO_SERVER);
    assert!(
        wt.join().unwrap(),
        "idle once the holder gave the ticket back"
    );
    assert!(
        r.lock_writer(TO_SERVER, END_CLIENT, 77, 5, &waits()),
        "it never took the ticket"
    );
    let cancelled = || true;
    let w = Waits {
        cancel: &cancelled,
        ..waits()
    };
    assert!(
        !r.wait_writer_idle(TO_SERVER, &w),
        "a cancel while the holder writes: the caller must not write"
    );
    r.unlock_writer(TO_SERVER);
    assert!(r.wait_writer_idle(TO_SERVER, &w), "idle wins over a cancel");
}

#[test]
fn flush_ends_broken_when_the_reader_leaves_during_the_wait() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, b"unread");
    let m2 = m.clone();
    let fl = std::thread::spawn(move || flush(&ring(&m2), END_CLIENT, &waits()));
    std::thread::sleep(Duration::from_millis(20));
    assert!(!fl.is_finished());
    srv_end_closed(&srv(&m, CAP_MIN), END_SERVER);
    assert_eq!(fl.join().unwrap(), Stop::PeerClosed);
    assert_eq!(
        flush(&r, END_CLIENT, &waits()),
        Stop::Done,
        "a reader already gone: nothing to wait for"
    );
}

#[test]
fn the_server_counts_the_rings_unread_bytes_for_every_process() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, &pattern(300, 2));
    let mut s = srv(&m, CAP_MIN);
    assert_eq!(srv_avail(&s, TO_SERVER), 300);
    assert_eq!(srv_avail(&s, TO_CLIENT), 0);
    r.u64at(r.dir(TO_SERVER, P_TAIL))
        .store(CAP_MAX as u64 * 4, Ordering::SeqCst);
    assert!(
        srv_avail(&s, TO_SERVER) <= CAP_MIN as u64,
        "never more than the server's own capacity"
    );
    srv_disconnect(&mut s);
    assert_eq!(
        srv_avail(&s, TO_SERVER),
        0,
        "a disconnected ring owns nothing"
    );
}

#[test]
fn a_peer_cannot_fake_a_disconnect_to_the_server() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    put_all(&r, END_CLIENT, b"kept");
    r.u32at(H_STATE)
        .fetch_or(S_DISCONNECTED | S_MOVED, Ordering::SeqCst);
    let mut s = srv(&m, CAP_MIN);
    assert!(
        srv_owns_data(&s),
        "the shared word is not the server's record"
    );
    let mut got = vec![];
    srv_demote(&mut s, &mut |_, x, y| {
        got.extend_from_slice(x);
        got.extend_from_slice(y);
    });
    assert_eq!(got, b"kept", "the data still reaches Wine");
}

#[test]
fn a_cancel_ends_a_blocked_read() {
    let m = map(CAP_MIN);
    let flag = Arc::new(AtomicBool::new(false));
    let (m2, f2) = (m.clone(), flag.clone());
    let rd = std::thread::spawn(move || {
        let cancel = || f2.load(Ordering::SeqCst);
        let w = Waits {
            cancel: &cancel,
            ..waits()
        };
        let mut bounce = [0u8; 64];
        read(
            &ring(&m2),
            END_CLIENT,
            10,
            &mut |_| true,
            &mut bounce,
            true,
            &w,
        )
    });
    std::thread::sleep(Duration::from_millis(20));
    flag.store(true, Ordering::SeqCst);
    ring(&m).wake_all_words();
    assert_eq!(rd.join().unwrap(), (0, Stop::Cancelled));
}

#[test]
fn one_read_takes_every_contiguous_byte_up_to_its_length() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    let data = pattern(CAP_MIN as usize, 3);
    assert_eq!(put_all(&r, 0, &data), (data.len(), Stop::Done));
    let (got, s) = get(&r, 1, 40_000, false);
    assert_eq!((got.len(), s), (40_000, Stop::Done));
    assert_eq!(got[..], data[..40_000]);
    let (rest, s) = get(&r, 1, CAP_MIN as usize, false);
    assert_eq!((rest.len(), s), (data.len() - 40_000, Stop::Done));
    assert_eq!(rest[..], data[40_000..]);
}

#[test]
fn a_continuing_step_stops_when_another_reader_moved_the_head() {
    let m = map(CAP_MIN);
    let r = ring(&m);
    let data = pattern(10_000, 9);
    assert_eq!(put_all(&r, 0, &data), (data.len(), Stop::Done));
    let mut b = [0u8; 100];
    let (t, h) = r.take_at(0, &mut b, false, None);
    assert!(matches!(t, Take::Got(100)));
    assert!(matches!(r.take(0, &mut b, false), Take::Got(100)));
    assert!(matches!(
        r.take_at(0, &mut b, false, Some(h)),
        (Take::Empty, _)
    ));
    assert_eq!(r.avail(0), 10_000 - 200);
    let (t, _) = r.take_at(0, &mut b, false, Some(h + 100));
    assert!(matches!(t, Take::Got(100)));
    assert_eq!(b[..], data[200..300]);
}
