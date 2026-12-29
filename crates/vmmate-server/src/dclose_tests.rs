// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The client's half of deferred closes on a ring header of its own (no server process): the
//! "server" here is [`take`], which empties a slot the way server/dq.rs does. The rules against a
//! real registry are in server/dq_tests.rs.

use super::*;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// A ring header (the slots live in it); D's code never looks past it.
struct Hdr(Vec<u64>);
impl Hdr {
    fn new(features: u32) -> Hdr {
        let h = Hdr(vec![0u64; HEADER_SIZE / 8]);
        h.ring().a32(H_FEATURES).store(features, Ordering::Relaxed);
        h
    }
    fn ring(&self) -> Ring {
        Ring {
            base: self.0.as_ptr() as *mut u8,
        }
    }
}

/// A process with D on that has sent its first request (which claims its slot).
fn dq(r: &Ring, pid: u32) -> DClose {
    let d = DClose::new();
    assert!(d.enable(r, pid, pid + 1000));
    assert_eq!(d.slot_word(), 0, "no slot before the first request");
    assert_eq!(d.before(r, &req(OP_PING, &[]), true), Verdict::Send);
    d
}

/// What the server does with slot `s` (server/dq.rs `apply`): every value marked, "closed",
/// then out, the count down.
fn take(r: &Ring, s: usize) -> Vec<u32> {
    let mut out = Vec::new();
    for i in 0..DQ_DEPTH {
        let w = r.dq32(s, DQ_VALUES + 4 * i);
        let v = w.load(Ordering::SeqCst);
        if v != 0
            && w.compare_exchange(v, v | DQ_TAKEN, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            out.push(v);
            w.store(0, Ordering::SeqCst);
            r.dq32(s, DQ_COUNT).fetch_sub(1, Ordering::SeqCst);
        }
    }
    out
}

/// The server marks a value before it closes the handle and clears it after: in between, the
/// handle's shadow is still in the mirror, so the value must still count as queued (the mirror
/// misses, a second close is invalid), the owner can no longer take it back, and its word is
/// not free for another close.
#[test]
fn a_value_the_server_is_closing_is_still_queued() {
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    let d = dq(&r, 100);
    opened(&d, h(3));
    assert_eq!(close(&d, &r, h(3)), DONE);
    let s = d.slot_word() as usize - 1;
    let w = r.dq32(s, DQ_VALUES);
    assert_eq!(w.load(Ordering::Relaxed), h(3));
    // the server's mark; the close itself has not happened yet
    w.store(h(3) | DQ_TAKEN, Ordering::SeqCst);
    assert!(d.pending(&r) && d.queued(&r, h(3)) && !d.queued(&r, h(4)));
    assert_eq!(close(&d, &r, h(3)), INVALID);
    // another close goes to the next word, never over the marked one
    opened(&d, h(4));
    assert_eq!(close(&d, &r, h(4)), DONE);
    assert_eq!(w.load(Ordering::Relaxed), h(3) | DQ_TAKEN);
    assert_eq!(r.dq32(s, DQ_VALUES + 4).load(Ordering::Relaxed), h(4));
    // the close is through: the word is cleared, the value forgotten, a close of it a request
    w.store(0, Ordering::SeqCst);
    r.dq32(s, DQ_COUNT).fetch_sub(1, Ordering::SeqCst);
    assert!(!d.queued(&r, h(3)) && d.queued(&r, h(4)));
    assert_eq!(close(&d, &r, h(3)), Verdict::Send);
    assert_eq!(take(&r, s), [h(4)]);
    assert!(!d.pending(&r));
}

fn h(i: u32) -> u32 {
    native_handle(i)
}

fn reply(handle: u32) -> [u8; FIXED] {
    let mut f = [0u8; FIXED];
    put32(&mut f, 8, handle);
    f
}

/// An open's success reply naming `handle`.
fn opened(d: &DClose, handle: u32) {
    let q = describe(OP_OPEN_KEY, &[0u8; FIXED], None);
    d.after(&q, Some((0, &reply(handle))));
}

fn req(op: u32, fields: &[(usize, u32)]) -> Req {
    let mut f = [0u8; FIXED];
    for &(o, v) in fields {
        put32(&mut f, o, v);
    }
    describe(op, &f, None)
}

fn close(d: &DClose, r: &Ring, handle: u32) -> Verdict {
    d.before(r, &req(OP_CLOSE_HANDLE, &[(12, handle)]), true)
}

const INVALID: Verdict = Verdict::Local(STATUS_INVALID_HANDLE);
const DONE: Verdict = Verdict::Local(0);

#[test]
fn off_without_the_servers_bit_or_the_switch() {
    // mixed versions: a server that predates the word has zero there
    let old = Hdr::new(0);
    let d = DClose::new();
    assert!(!d.enable(&old.ring(), 77, 4));
    assert!(!d.on());
    // some other feature bit is not this one
    let other = Hdr::new(!HF_DCLOSE);
    assert!(!d.enable(&other.ring(), 77, 4));
    assert!(!d.on() && d.slot_word() == 0);
    // never enabled: nothing is on, and the header stays untouched
    let new = Hdr::new(HF_DCLOSE);
    assert!(!DClose::new().on());
    assert!(new.0[DQ_BASE / 8..].iter().all(|&w| w == 0));
    // a process without a Unix pid cannot own a slot
    assert!(!d.enable(&new.ring(), 0, 4));
    assert!(d.enable(&new.ring(), 77, 4) && d.on());
}

#[test]
fn a_deferred_close_is_remembered_exactly_while_it_is_queued() {
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    let d = dq(&r, 100);
    assert!(!d.pending(&r) && !d.queued(&r, h(3)));
    opened(&d, h(3));
    // not deferred yet: nothing is queued, the mirror may answer
    assert!(!d.queued(&r, h(3)));
    assert_eq!(close(&d, &r, h(3)), DONE);
    let s = d.slot_word() as usize - 1;
    assert_eq!(r.dq32(s, DQ_OWNER).load(Ordering::Relaxed), 100);
    assert_eq!(r.dq32(s, DQ_WINPID).load(Ordering::Relaxed), 1100);
    assert_eq!(r.dq32(s, DQ_COUNT).load(Ordering::Relaxed), 1);
    // queued: the mirror must miss, a second close is invalid, other handles are untouched
    assert!(d.pending(&r) && d.queued(&r, h(3)) && !d.queued(&r, h(4)) && !d.queued(&r, 0));
    assert_eq!(close(&d, &r, h(3)), INVALID);
    assert_eq!(close(&d, &r, h(3)), INVALID);
    // the server takes it: forgotten at once, whatever this process did or did not send
    assert_eq!(take(&r, s), [h(3)]);
    assert!(!d.queued(&r, h(3)) && !d.pending(&r));
    // a close of the value now is a request (the server answers it; it may be a new handle)
    assert_eq!(close(&d, &r, h(3)), Verdict::Send);
    // the server gave the value out again: the new handle closes like the first
    opened(&d, h(3));
    assert_eq!(close(&d, &r, h(3)), DONE);
    assert_eq!(take(&r, s), [h(3)]);
    assert_eq!(
        [ctr::DCLOSE, ctr::DINVAL, ctr::DSYNC].map(|c| d.count(c)),
        [2, 2, 1]
    );
}

#[test]
fn only_this_process_s_own_unchanged_opens_are_deferred() {
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    let d = dq(&r, 100);
    let send = |d: &DClose, q: Req, status: u32, made: u32| {
        assert_eq!(d.before(&r, &q, true), Verdict::Send);
        d.after(&q, Some((status, &reply(made))));
    };
    // never opened here (inherited, duplicated in, made by another process): a request
    assert_eq!(close(&d, &r, h(1)), Verdict::Send);
    // a create's success reply records too, an existing key's included
    let create = |attr| describe(OP_CREATE_KEY, &[0u8; FIXED], Some((0, attr)));
    send(&d, create(0), 0, h(1));
    assert_eq!(close(&d, &r, h(1)), DONE);
    send(&d, create(0), STATUS_OBJECT_NAME_EXISTS, h(2));
    assert_eq!(close(&d, &r, h(2)), DONE);
    // inheritable handles are not recorded (open: attributes at 20; create: the objattr's)
    send(&d, req(OP_OPEN_KEY, &[(20, OBJ_INHERIT)]), 0, h(5));
    assert_eq!(close(&d, &r, h(5)), Verdict::Send);
    send(&d, create(OBJ_INHERIT), 0, h(6));
    assert_eq!(close(&d, &r, h(6)), Verdict::Send);
    // a create whose attributes could not be read is not recorded
    send(&d, describe(OP_CREATE_KEY, &[0u8; FIXED], None), 0, h(7));
    assert_eq!(close(&d, &r, h(7)), Verdict::Send);
    // a failed open records nothing, and an open that needs the token is not an answer yet
    send(&d, req(OP_OPEN_KEY, &[]), 0xc000_0034, 0);
    send(&d, req(OP_OPEN_KEY, &[]), STATUS_VMM_NEED_TOKEN, h(8));
    assert_eq!(close(&d, &r, h(8)), Verdict::Send);
    // each of these forgets the handle it names
    for (i, q) in [
        req(OP_SET_HANDLE_INFO, &[(12, h(20))]),
        req(OP_DUP_HANDLE, &[(16, h(20))]),
        req(OP_SET_REGISTRY_NOTIFICATION, &[(12, h(20))]),
        req(OP_ADOPT, &[(12, h(20))]),
    ]
    .into_iter()
    .enumerate()
    {
        opened(&d, h(20));
        send(&d, q, 0, 0);
        assert_eq!(close(&d, &r, h(20)), Verdict::Send, "case {i}");
    }
    // a duplicate's result is not this process's own open (and may replace the source in place)
    opened(&d, h(21));
    send(&d, req(OP_DUP_HANDLE, &[(16, h(9))]), 0, h(21));
    assert_eq!(close(&d, &r, h(21)), Verdict::Send);
    // any error reply naming the handle forgets it; a success or a warning does not
    opened(&d, h(22));
    send(&d, req(OP_GET_KEY_VALUE, &[(12, h(22))]), 0x8000_0005, 0);
    send(&d, req(OP_SET_KEY_VALUE, &[(12, h(22))]), 0, 0);
    assert_eq!(close(&d, &r, h(22)), DONE);
    for q in [
        req(OP_SET_KEY_VALUE, &[(12, h(23))]),
        req(OP_OPEN_KEY, &[(12, h(23))]),
        req(OP_COMPARE_OBJECTS, &[(12, h(9)), (16, h(23))]),
        describe(OP_CREATE_KEY, &[0u8; FIXED], Some((h(23), 0))),
    ] {
        opened(&d, h(23));
        send(&d, q, 0xc000_0022, 0);
        assert_eq!(close(&d, &r, h(23)), Verdict::Send);
    }
    // a request that got no reply at all
    opened(&d, h(24));
    let q = req(OP_FLUSH_KEY, &[(12, h(24))]);
    assert_eq!(d.before(&r, &q, true), Verdict::Send);
    d.after(&q, None);
    assert_eq!(close(&d, &r, h(24)), Verdict::Send);
    // a caller that cannot take a local answer: the close is a request, and stays one
    opened(&d, h(25));
    let q = req(OP_CLOSE_HANDLE, &[(12, h(25))]);
    assert_eq!(d.before(&r, &q, false), Verdict::Send);
    assert_eq!(close(&d, &r, h(25)), Verdict::Send);
    // handles past the tracked range, and values that are no key handle, are never deferred
    for v in [
        h(TRACKED as u32),
        h(TRACKED as u32 + 9),
        0,
        0x44,
        0xffff_fffc,
    ] {
        opened(&d, v);
        assert_eq!(close(&d, &r, v), Verdict::Send, "{v:#x}");
    }
    opened(&d, h(TRACKED as u32 - 1));
    assert_eq!(close(&d, &r, h(TRACKED as u32 - 1)), DONE);
}

#[test]
fn a_full_slot_sends_the_close_and_requests_count_the_queue() {
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    let d = dq(&r, 100);
    for i in 0..DQ_DEPTH as u32 + 2 {
        opened(&d, h(i));
    }
    for i in 0..DQ_DEPTH as u32 {
        assert_eq!(close(&d, &r, h(i)), DONE);
    }
    let s = d.slot_word() as usize - 1;
    // the ninth goes as a request (the server empties the slot in front of it), and is no
    // longer this process's to defer afterwards
    assert_eq!(close(&d, &r, h(8)), Verdict::Send);
    assert_eq!(r.dq32(s, DQ_COUNT).load(Ordering::Relaxed), DQ_DEPTH as u32);
    assert_eq!(d.count(ctr::DFLUSH), 1);
    assert_eq!(close(&d, &r, h(8)), Verdict::Send);
    // in close order
    assert_eq!(take(&r, s), (0..8).map(h).collect::<Vec<_>>());
    assert_eq!(close(&d, &r, h(9)), DONE);
    // any request sent while something is queued counts as one that carried the queue
    assert_eq!(
        d.before(&r, &req(OP_SET_KEY_VALUE, &[(12, h(40))]), true),
        Verdict::Send
    );
    assert_eq!(d.count(ctr::DFLUSH), 3);
    take(&r, s);
    assert_eq!(
        d.before(&r, &req(OP_SET_KEY_VALUE, &[(12, h(40))]), true),
        Verdict::Send
    );
    assert_eq!(d.count(ctr::DFLUSH), 3);
    assert_eq!([d.count(ctr::DCLOSE), d.count(ctr::DSYNC)], [9, 2]);
}

#[test]
fn another_process_s_change_forgets_what_this_one_recorded() {
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    let d = dq(&r, 100);
    opened(&d, h(1));
    opened(&d, h(2));
    opened(&d, h(3));
    assert_eq!(close(&d, &r, h(1)), DONE);
    let s = d.slot_word() as usize - 1;
    assert_eq!(take(&r, s), [h(1)]);
    // the server: another process closed or replaced a handle of this one
    r.dq32(s, DQ_FOREIGN).fetch_add(1, Ordering::SeqCst);
    assert_eq!(close(&d, &r, h(2)), Verdict::Send);
    assert_eq!(close(&d, &r, h(3)), Verdict::Send);
    assert!(!d.pending(&r));
    // and the process defers nothing again (the server takes nothing more from the slot):
    // what it opens afterwards closes with requests, and no request names the slot
    opened(&d, h(2));
    assert_eq!(close(&d, &r, h(2)), Verdict::Send);
    assert_eq!(d.slot_word(), 0);
    assert_eq!(d.publish_word(&r), 0);
}

/// Review order (b): another process changes this table before this process has closed
/// anything. The slot is claimed when D starts, so the mark lands in it and the first close
/// after it is a request.
#[test]
fn a_change_before_the_first_close_is_seen() {
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    let d = dq(&r, 100);
    let s = d.slot_word() as usize - 1;
    assert_eq!(r.dq32(s, DQ_OWNER).load(Ordering::Relaxed), 100);
    opened(&d, h(1));
    r.dq32(s, DQ_FOREIGN).fetch_add(1, Ordering::SeqCst);
    assert_eq!(close(&d, &r, h(1)), Verdict::Send);
    assert!(take(&r, s).is_empty());
}

/// Review order (a): a close that began before the mark (its handle already CLOSING, so no
/// forget_all reaches it) must not defer once the mark is up: push compares with the value read
/// when the slot was claimed, which never moves. Two cases: no other thread has seen the mark
/// yet (the comparison alone stops it), and another thread saw it first (its give_up as well).
#[test]
fn a_mark_another_thread_saw_first_still_stops_a_close() {
    for t1_first in [false, true] {
        let hd = Hdr::new(HF_DCLOSE);
        let r = hd.ring();
        let d = dq(&r, 100);
        let s = d.slot_word() as usize - 1;
        opened(&d, h(1));
        opened(&d, h(5));
        // "T2" is between its ELIGIBLE -> CLOSING exchange and its push for h(5)
        d.state(h(5)).unwrap().store(CLOSING, Ordering::SeqCst);
        r.dq32(s, DQ_FOREIGN).fetch_add(1, Ordering::SeqCst);
        if t1_first {
            // "T1" sees the mark first (its forget_all skips h(5): it is CLOSING)
            assert_eq!(close(&d, &r, h(1)), Verdict::Send);
        } else {
            // the slot is still published: only the mark comparison can stop T2
            assert_eq!(d.slot_word() as usize - 1, s);
        }
        // "T2" goes on: it must not defer
        assert!(!d.push(&r, h(5)), "t1_first {t1_first}");
        assert!(take(&r, s).is_empty());
        assert_eq!(d.slot_word(), 0);
    }
}

/// Review (verify) finding: a slot whose mark is already up when it is claimed is one the server
/// will never take from (a touched slot this pid's image owned before an exec, or a touch
/// between the claim and the mark's read). The process defers nothing, so no close is answered
/// "done" and left in a slot nobody empties.
#[test]
fn a_slot_marked_before_its_claim_is_never_used() {
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    // the image before an exec: same Unix pid and Windows pid, its slot touched
    let before = dq(&r, 100);
    let s = before.slot_word() as usize - 1;
    r.dq32(s, DQ_FOREIGN).fetch_add(1, Ordering::SeqCst);
    let after = dq(&r, 100);
    assert_eq!(after.slot_word(), 0);
    opened(&after, h(1));
    assert_eq!(close(&after, &r, h(1)), Verdict::Send);
    assert!(take(&r, s).is_empty() && !after.pending(&r));
    // a fresh claim of a free slot whose mark a racing touch already raised: the same
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    r.dq32(0, DQ_FOREIGN).store(1, Ordering::SeqCst);
    let d = dq(&r, 200);
    assert_eq!(d.slot_word(), 0);
    assert_eq!(
        r.dq32(0, DQ_OWNER).load(Ordering::SeqCst),
        200,
        "claimed, then left"
    );
    opened(&d, h(2));
    assert_eq!(close(&d, &r, h(2)), Verdict::Send);
    assert!(take(&r, 0).is_empty());
}

#[test]
fn slots_are_one_per_process_bounded_and_reused() {
    let hd = Hdr::new(HF_DCLOSE);
    let r = hd.ring();
    let procs: Vec<DClose> = (0..DQ_SLOTS as u32 + 1).map(|i| dq(&r, 500 + i)).collect();
    let mut seen = Vec::new();
    for (i, d) in procs.iter().enumerate() {
        opened(d, h(1));
        let v = close(d, &r, h(1));
        if i < DQ_SLOTS {
            assert_eq!(v, DONE);
            // one slot, kept
            opened(d, h(2));
            assert_eq!(close(d, &r, h(2)), DONE);
            let w = d.slot_word();
            assert!(w != 0 && !seen.contains(&w));
            seen.push(w);
        } else {
            // no slot left: this process closes with requests, publishes no slot, and says so
            assert_eq!(v, Verdict::Send);
            assert_eq!(d.slot_word(), 0);
            assert_eq!(d.count(ctr::DNOSLOT), 1);
            assert!(!d.pending(&r));
        }
    }
    // a process restarted in place (an exec keeps the Unix pid) finds its slot and what is in it
    let again = DClose::new();
    assert!(again.enable(&r, 500, 1500));
    opened(&again, h(7));
    assert_eq!(close(&again, &r, h(7)), DONE);
    assert_eq!(again.slot_word(), procs[0].slot_word());
    let s = again.slot_word() as usize - 1;
    assert_eq!(take(&r, s), [h(1), h(2), h(7)]);
    // the server freed the slot under a process (its pid's previous owner exited late): it
    // stops deferring instead of writing into a slot that is not its own
    r.dq32(s, DQ_OWNER).store(0, Ordering::SeqCst);
    opened(&again, h(8));
    assert_eq!(close(&again, &r, h(8)), Verdict::Send);
    assert_eq!(again.slot_word(), 0);
    assert!(take(&r, s).is_empty());
}

#[test]
fn describe_reads_wines_request_fields() {
    let q = req(OP_OPEN_KEY, &[(12, 0x1000_0010), (20, 0x40)]);
    assert_eq!((q.h, q.h2, q.record), (0x1000_0010, 0, true));
    assert!(!req(OP_OPEN_KEY, &[(20, 0x42)]).record);
    let q = describe(OP_CREATE_KEY, &[0xffu8; FIXED], Some((0x1000_0020, 0x40)));
    assert_eq!((q.h, q.record), (0x1000_0020, true));
    assert_eq!(describe(OP_LOAD_REGISTRY, &[0u8; FIXED], Some((9, 0))).h, 9);
    assert_eq!(req(OP_DUP_HANDLE, &[(12, 5), (16, 6)]).h, 6);
    let q = req(OP_COMPARE_OBJECTS, &[(12, 5), (16, 6)]);
    assert_eq!((q.h, q.h2), (5, 6));
    for op in [OP_INHERIT, OP_PING, OP_STATS] {
        assert_eq!(req(op, &[(12, 5)]).h, 0);
    }
    assert_eq!(req(OP_SET_SECURITY_OBJECT, &[(12, 5)]).h, 5);
    // a short struct reads as zeros, never past its end
    assert_eq!(describe(OP_CLOSE_HANDLE, &[1, 2, 3], None).h, 0);
}

#[test]
fn the_switch_names_the_registry_piece() {
    for v in [
        "1",
        " 1 ",
        "reg",
        "REG",
        "files,reg",
        "basic reg",
        "reg,nonsense",
        "\treg\n",
    ] {
        assert!(names_reg(v.as_bytes()), "{v:?}");
    }
    for v in [
        "",
        "0",
        "off",
        "OFF",
        " 0 ",
        "files",
        "basic,chmod",
        "regs",
        "re g",
        "11",
        "on",
    ] {
        assert!(!names_reg(v.as_bytes()), "{v:?}");
    }
}

/// Several threads close and reopen handles of their own and race on shared ones while a
/// "server" thread empties the slot: every deferred close is taken exactly once, a close of
/// one handle is answered "closed" by at most one thread, and nothing is left behind.
#[test]
fn threads_close_while_the_server_takes() {
    const THREADS: u32 = 4;
    const ROUNDS: u32 = if cfg!(miri) { 50 } else { 20_000 };
    let hd = Arc::new(Hdr::new(HF_DCLOSE));
    let d = Arc::new(dq(&hd.ring(), 100));
    // claim the slot up front so that the server thread knows it
    opened(&d, h(4000));
    assert_eq!(close(&d, &hd.ring(), h(4000)), DONE);
    let s = d.slot_word() as usize - 1;
    assert_eq!(take(&hd.ring(), s), [h(4000)]);
    let stop = Arc::new(AtomicBool::new(false));
    let server = {
        let (hd, stop) = (hd.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut taken = std::collections::HashMap::<u32, u64>::new();
            loop {
                let done = stop.load(Ordering::Acquire);
                for v in take(&hd.ring(), s) {
                    *taken.entry(v).or_default() += 1;
                }
                if done {
                    return taken;
                }
                std::hint::spin_loop();
            }
        })
    };
    let barrier = Arc::new(std::sync::Barrier::new(THREADS as usize));
    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (hd, d, barrier) = (hd.clone(), d.clone(), barrier.clone());
            std::thread::spawn(move || {
                let r = hd.ring();
                // deferred closes per handle value, and "closed" answers on the shared handle
                let mut deferred = std::collections::HashMap::<u32, u64>::new();
                let mut shared_wins = 0u64;
                for round in 0..ROUNDS {
                    // a handle of this thread's own: opened, closed once, closed again
                    let own = h(100 + t * 16 + round % 16);
                    opened(&d, own);
                    match close(&d, &r, own) {
                        DONE => {
                            *deferred.entry(own).or_default() += 1;
                            // the second close: invalid while queued, a request once taken
                            assert_ne!(close(&d, &r, own), DONE);
                        }
                        Verdict::Send => {}
                        v => panic!("first close of an own handle answered {v:?}"),
                    }
                    // every 64th round all threads close one shared handle at once
                    if round % 64 == 0 {
                        let sh = h(2000 + (round / 64) % 512);
                        if t == 0 {
                            opened(&d, sh);
                        }
                        barrier.wait();
                        if close(&d, &r, sh) == DONE {
                            *deferred.entry(sh).or_default() += 1;
                            shared_wins += 1;
                        }
                        barrier.wait();
                    }
                }
                (deferred, shared_wins)
            })
        })
        .collect();
    let mut deferred = std::collections::HashMap::<u32, u64>::new();
    let mut shared_wins = 0;
    for w in workers {
        let (m, wins) = w.join().unwrap();
        for (k, v) in m {
            *deferred.entry(k).or_default() += v;
        }
        shared_wins += wins;
    }
    stop.store(true, Ordering::Release);
    let taken = server.join().unwrap();
    // each value the process was told is closed reached the server exactly as often
    assert_eq!(taken, deferred);
    // one shared handle per race, closed by at most one thread
    assert!(shared_wins <= (ROUNDS as u64).div_ceil(64));
    assert!(shared_wins > 0);
    let r = hd.ring();
    assert_eq!(r.dq32(s, DQ_COUNT).load(Ordering::SeqCst), 0);
    assert!(!d.pending(&r));
    assert_eq!(d.count(ctr::DCLOSE), deferred.values().sum::<u64>() + 1);
}
