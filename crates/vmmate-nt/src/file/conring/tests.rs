// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! CON1 ring tests: ordering, interleaved writers, the flush points (a server request after
//! committed writes, a read, a query, a close, a process exit, the doorbell), redirected handles,
//! a child on its parent's console, the barrier, the conhost state machine, hostile headers.

use super::*;
use std::collections::VecDeque;
use std::vec::Vec;

struct Mem {
    p: *mut u8,
    n: usize,
}

impl Mem {
    fn new(n: usize) -> Mem {
        // SAFETY: an anonymous private mapping owned by the Mem.
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                n,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        Mem { p: p.cast(), n }
    }
}

impl Drop for Mem {
    fn drop(&mut self) {
        // SAFETY: the Mem's own mapping.
        unsafe { libc::munmap(self.p.cast(), self.n) };
    }
}

fn lone_ring(generation: u32) -> (Mem, Ring) {
    let mem = Mem::new(SLOT_SIZE);
    // SAFETY: SLOT_SIZE bytes, page-aligned, alive as long as the Mem.
    let r = unsafe { Ring::at(mem.p) };
    assert!(r.format(generation, 0x10, 0x11));
    r.set_ready();
    (mem, r)
}

const CONSOLE: u64 = 0x10;
const SRV: u64 = 0x11;
const BUF: u64 = 0x20;
const BUF2: u64 = 0x21;
const OUT: u64 = 0x30;
const PIPE: u64 = 0x40;
const PARENT: usize = 3;
const CHILD: usize = 5;
const OPTS: u32 = 0x20;
/// a request the server hands conhost (Wine's IOCTL_CONDRV_READ_CONSOLE, say)
const READ: u32 = 0x0050_0010;
const GET_INFO: u32 = 0x0050_0044;
const CLOSE: u32 = 0x0050_0070;

/// The ring's two objects as separate buffers (a stale offset into the wrong one shows).
fn two_buffers() -> (Mem, Mem, Map) {
    let (h, d) = (Mem::new(HDR_SIZE), Mem::new(DATA_SIZE));
    // SAFETY: HDR_SIZE and DATA_SIZE bytes, page-aligned, alive as long as the Mems.
    let m = unsafe { Map::split(h.p, d.p) };
    (h, d, m)
}

struct Srv {
    _mem: (Mem, Mem),
    m: Map,
    owners: [AtomicU64; SLOTS],
    generation: AtomicU32,
}

impl Srv {
    /// A console with conhost attached, buffer BUF (conhost id 1) active, output object OUT,
    /// process region PARENT on it.
    fn new() -> Srv {
        let (h, d, m) = two_buffers();
        m.format(77, 1);
        let s = Srv {
            _mem: (h, d),
            m,
            owners: [const { AtomicU64::new(0) }; SLOTS],
            generation: AtomicU32::new(1),
        };
        server_console(&s.m, &s.owners, &s.generation, CONSOLE, SRV, true);
        assert!(server_ready(&s.m, CONSOLE));
        server_buffer(&s.m, BUF, CONSOLE, 1, true);
        server_active(&s.m, CONSOLE, 1);
        s.m.route_set(
            OUT,
            Some(Route {
                kind: kind::OUTPUT,
                slot: 0,
                generation: 0,
                id: 0,
            }),
        );
        s.m.proc_set(PARENT, CONSOLE);
        s
    }

    fn ring(&self) -> Ring {
        let r = self.m.route(SRV).expect("server route");
        assert_eq!(r.kind, kind::SERVER);
        self.m.ring(r.slot as usize).unwrap()
    }

    fn host(&self) -> Host {
        let r = self.m.route(SRV).unwrap();
        let mut h = Host::new();
        h.handle = 1;
        h.slot = r.slot as usize;
        h.generation = r.generation;
        h
    }

    fn write(&self, obj: u64, region: usize, data: &[u8]) -> i32 {
        write_one(
            &self.m,
            obj,
            Some(region),
            Some(OPTS),
            WRITE_FILE,
            Some(data),
        )
    }
}

/// conhost's server, faked: a queue of requests; it may commit a ring write while it is called.
struct Fake {
    queue: VecDeque<(u32, u32, Vec<u8>)>,
    /// (plain, status reported, signal) per call
    calls: Vec<(i32, u32, i32)>,
    during: Option<(Ring, u32, Vec<u8>)>,
}

impl Fake {
    fn new() -> Fake {
        Fake {
            queue: VecDeque::new(),
            calls: Vec::new(),
            during: None,
        }
    }

    fn push(&mut self, code: u32, data: &[u8]) {
        self.queue.push_back((code, 9, data.to_vec()));
    }
}

unsafe extern "C" fn fwd(ctx: *mut libc::c_void, c: *mut ConReq, plain: i32) -> u32 {
    // SAFETY: the tests pass a Fake and a valid request.
    let (f, c) = unsafe { (&mut *(ctx as *mut Fake), &mut *c) };
    f.calls.push((plain, c.status, c.signal));
    if let Some((ring, g, d)) = f.during.take() {
        assert_eq!(ring.write(g, WRITE_FILE, 1, &d), Ok(false));
    }
    let Some((code, output, data)) = f.queue.front() else {
        return STATUS_PENDING;
    };
    if data.len() > c.reply_cap as usize {
        c.out_size = data.len() as u32;
        c.reply_size = 0;
        return STATUS_BUFFER_OVERFLOW;
    }
    // SAFETY: reply_cap bytes at reply.
    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), c.reply, data.len()) };
    c.code = *code;
    c.output = *output;
    c.out_size = 0;
    c.reply_size = data.len() as u32;
    f.queue.pop_front();
    0
}

#[derive(Debug, PartialEq, Eq)]
struct Got {
    error: u32,
    code: u32,
    data: Vec<u8>,
    out_size: u32,
}

/// One get_next_console_request of conhost: reporting "status", with input signal "signal".
fn call(h: &mut Host, ring: &Ring, f: &mut Fake, status: u32, signal: i32, cap: usize) -> Got {
    let mut buf = std::vec![0u8; cap];
    let mut c = ConReq {
        handle: 1,
        signal,
        status,
        in_size: 0,
        in_ptr: core::ptr::null(),
        reply: buf.as_mut_ptr(),
        reply_cap: cap as u32,
        code: 0,
        output: 0,
        out_size: 0,
        reply_size: 0,
        error: 0,
    };
    // SAFETY: c and its buffer are valid; ctx is a Fake.
    unsafe { host_call(h, ring, &mut c, fwd, (f as *mut Fake).cast(), 0) };
    Got {
        error: c.error,
        code: c.code,
        data: buf[..c.reply_size as usize].to_vec(),
        out_size: c.out_size,
    }
}

fn w(d: &[u8]) -> Got {
    Got {
        error: 0,
        code: WRITE_FILE,
        data: d.to_vec(),
        out_size: 0,
    }
}

fn req(code: u32, d: &[u8]) -> Got {
    Got {
        error: 0,
        code,
        data: d.to_vec(),
        out_size: 0,
    }
}

fn pending() -> Got {
    Got {
        error: STATUS_PENDING,
        code: 0,
        data: Vec::new(),
        out_size: 0,
    }
}

/// Drains the ring the way conhost's hook does, without a server.
fn drain(r: &Ring) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while let (Some(e), _) = r.first() {
        let mut b = std::vec![0u8; e.len as usize];
        r.read(&e, &mut b);
        r.consume(&e);
        out.push(b);
    }
    out
}

#[test]
fn con_req_matches_the_c_glue() {
    // struct vmm_con_req in engine/nt/vmmate_nt.h
    assert_eq!(core::mem::size_of::<ConReq>(), 56);
    assert_eq!(core::mem::offset_of!(ConReq, in_ptr), 16);
    assert_eq!(core::mem::offset_of!(ConReq, reply), 24);
    assert_eq!(core::mem::offset_of!(ConReq, reply_cap), 32);
    assert_eq!(core::mem::offset_of!(ConReq, error), 52);
}

#[test]
fn layout_fits_pages_and_lines() {
    assert!(SLOT_SIZE.is_multiple_of(PAGE));
    assert_eq!(WRITE_CONSOLE, 0x0050_8078);
    assert_eq!(WRITE_FILE, 0x0050_807c);
    // the server's, the writers' and conhost's words sit on their own 128-byte lines
    const { assert!(S_BARRIER + 4 <= W_RESERVE && W_INFLIGHT + 4 <= C_DRAINED) };
    assert_eq!(tag_pos(tag(5, ST_COMMITTED, 7)), Some(5));
    assert_eq!(tag_len(tag(5, ST_COMMITTED, 7)), 7);
    assert_eq!(tag_pos(0), None, "a cleared header names no position");
}

#[test]
fn one_writer_in_order_across_laps() {
    let (_m, r) = lone_ring(4);
    let mut want = Vec::new();
    let mut got = Vec::new();
    for i in 0..5000u32 {
        let d: Vec<u8> = (0..(i % 700) + 1).map(|k| (i + k) as u8).collect();
        match r.write(4, WRITE_FILE, 1, &d) {
            Ok(_) => want.push(d),
            Err(Refused::Full) => {
                got.extend(drain(&r));
                r.write(4, WRITE_FILE, 1, &d).unwrap();
                want.push(d);
            }
            Err(e) => panic!("{e:?}"),
        }
    }
    got.extend(drain(&r));
    assert!(r.end() > 3 * CAP as u64, "several laps, with tail padding");
    assert_eq!(got, want);
    assert_eq!(r.drained(), r.end());
}

#[test]
fn full_ring_refuses_and_nothing_is_overwritten() {
    let (_m, r) = lone_ring(2);
    let d = [7u8; MAX_DATA];
    let mut n = 0;
    while r.write(2, WRITE_FILE, 1, &d).is_ok() {
        n += 1;
    }
    assert_eq!(r.write(2, WRITE_FILE, 1, &d), Err(Refused::Full));
    assert_eq!(n, CAP / round(ENTRY_HDR + MAX_DATA));
    assert_eq!(
        r.write(2, WRITE_FILE, 1, &[0u8; MAX_DATA + 1]),
        Err(Refused::Gone),
        "too long for an entry"
    );
    assert_eq!(drain(&r).len(), n);
    assert!(r.write(2, WRITE_FILE, 1, &d).is_ok());
}

#[test]
fn two_interleaved_writers_keep_their_own_order() {
    let (_m, r) = lone_ring(3);
    const N: u32 = 20_000;
    let seen = std::thread::scope(|s| {
        for id in 0..2u8 {
            s.spawn(move || {
                for seq in 0..N {
                    let mut d = std::vec![id; 5 + (seq as usize * 37) % 400];
                    d[1..5].copy_from_slice(&seq.to_le_bytes());
                    loop {
                        match r.write(3, WRITE_CONSOLE, id as u32, &d) {
                            Ok(_) => break,
                            Err(Refused::Full) => std::thread::yield_now(),
                            Err(e) => panic!("{e:?}"),
                        }
                    }
                }
            });
        }
        let reader = s.spawn(move || {
            let t0 = std::time::Instant::now();
            let mut next = [0u32; 2];
            while next != [N, N] {
                assert!(t0.elapsed().as_secs() < 60, "stalled at {next:?}");
                let (Some(e), _) = r.first() else {
                    std::thread::yield_now();
                    continue;
                };
                let mut b = std::vec![0u8; e.len as usize];
                r.read(&e, &mut b);
                r.consume(&e);
                let id = b[0] as usize;
                assert_eq!(e.output as usize, id);
                let seq = u32::from_le_bytes(b[1..5].try_into().unwrap());
                assert_eq!(seq, next[id], "writer {id} out of order");
                assert!(b[5..].iter().all(|&x| x == id as u8), "torn entry");
                assert_eq!(b.len(), 5 + (seq as usize * 37) % 400);
                next[id] += 1;
            }
            next
        });
        reader.join().unwrap()
    });
    assert_eq!(seen, [N, N]);
    assert_eq!(r.drained(), r.end());
    assert!(!r.poisoned());
}

#[test]
fn routes_resolve_buffers_outputs_and_a_childs_console() {
    let s = Srv::new();
    assert_eq!(s.write(BUF, PARENT, b"a"), W_DONE);
    assert_eq!(
        s.write(OUT, PARENT, b"b"),
        W_DONE,
        "the output object writes to the active buffer"
    );
    // a child that inherited the console: its own region names the same console
    assert_eq!(s.write(OUT, CHILD, b"x"), W_NONE, "not attached yet");
    s.m.proc_set(CHILD, CONSOLE);
    assert_eq!(s.write(OUT, CHILD, b"c"), W_DONE);
    assert_eq!(s.write(BUF, CHILD, b"d"), W_DONE);
    assert_eq!(s.write(OUT, PARENT, b"e"), W_DONE);
    let r = s.ring();
    let mut outs = Vec::new();
    while let (Some(e), _) = r.first() {
        let mut b = [0u8; 1];
        r.read(&e, &mut b);
        r.consume(&e);
        outs.push((b[0], e.output));
    }
    assert_eq!(
        outs,
        [(b'a', 1), (b'b', 1), (b'c', 1), (b'd', 1), (b'e', 1)]
    );
}

#[test]
fn writers_wait_until_conhost_drains_the_ring() {
    let (_h, _d, m) = two_buffers();
    m.format(77, 1);
    let owners = [const { AtomicU64::new(0) }; SLOTS];
    let generation = AtomicU32::new(1);
    server_console(&m, &owners, &generation, CONSOLE, SRV, true);
    server_buffer(&m, BUF, CONSOLE, 1, true);
    let r = m.ring(m.route(SRV).unwrap().slot as usize).unwrap();
    assert!(
        r.open(m.route(SRV).unwrap().generation),
        "conhost's hook may serve it"
    );
    assert_eq!(
        write_one(&m, BUF, Some(PARENT), Some(OPTS), WRITE_FILE, Some(b"x")),
        W_NONE,
        "K4.2 as before"
    );
    assert_eq!(server_barrier(&m, 0x99), 0);
    assert!(!server_ready(&m, 0x99), "no slot");
    assert!(server_ready(&m, CONSOLE));
    assert_eq!(
        write_one(&m, BUF, Some(PARENT), Some(OPTS), WRITE_FILE, Some(b"x")),
        W_DONE
    );
}

#[test]
fn redirected_and_unknown_handles_stay_on_their_path() {
    let s = Srv::new();
    assert_eq!(
        s.write(PIPE, PARENT, b"to a pipe"),
        W_NONE,
        "a pipe or file has no route"
    );
    assert_eq!(s.write(OUT, 9, b"x"), W_NONE, "a process with no console");
    assert_eq!(
        write_one(&s.m, OUT, None, Some(OPTS), WRITE_FILE, Some(b"x")),
        W_NONE,
        "no K2 region"
    );
    assert_eq!(
        write_one(&s.m, SRV, Some(PARENT), Some(OPTS), WRITE_FILE, Some(b"x")),
        W_NONE,
        "conhost's own handle"
    );
    assert_eq!(
        write_one(
            &s.m,
            CONSOLE,
            Some(PARENT),
            Some(OPTS),
            WRITE_FILE,
            Some(b"x")
        ),
        W_NONE
    );
    assert_eq!(
        write_one(&s.m, BUF, Some(PARENT), Some(OPTS), READ, Some(b"x")),
        W_NONE,
        "only writes"
    );
    assert!(s.ring().first().0.is_none());
}

#[test]
fn what_cannot_go_to_the_ring_waits_for_conhost() {
    let s = Srv::new();
    assert_eq!(
        write_one(&s.m, BUF, Some(PARENT), None, WRITE_FILE, Some(b"x")),
        W_SYNC,
        "options not learnt"
    );
    assert_eq!(
        write_one(&s.m, BUF, Some(PARENT), Some(OPTS), WRITE_FILE, None),
        W_SYNC,
        "too long"
    );
    let big = std::vec![1u8; MAX_DATA];
    let mut n = 0;
    while s.write(BUF, PARENT, &big) == W_DONE {
        n += 1;
    }
    assert!(n > 0);
    let last = loop {
        match s.write(BUF, PARENT, b"x") {
            W_DONE => continue,
            r => break r,
        }
    };
    assert_eq!(last, W_SYNC, "full");
}

#[test]
fn barrier_holds_writes_behind_requests_nobody_waits_for() {
    let s = Srv::new();
    let r = s.ring();
    // CreateConsoleScreenBuffer: INIT_OUTPUT queued with no async, the call returns at once
    let init = server_barrier(&s.m, CONSOLE);
    assert_ne!(init, 0);
    server_buffer(&s.m, BUF2, CONSOLE, 2, true);
    assert_eq!(r.barrier(), 1);
    assert_eq!(s.write(BUF2, PARENT, b"new"), W_SYNC, "behind INIT_OUTPUT");
    assert_eq!(
        s.write(OUT, PARENT, b"old"),
        W_SYNC,
        "any handle of the console"
    );
    // SetConsoleActiveScreenBuffer as well
    let activate = server_barrier(&s.m, CONSOLE);
    // conhost reports INIT_OUTPUT, then ACTIVATE
    server_unbarrier(&s.m, init);
    assert_eq!(s.write(BUF2, PARENT, b"x"), W_SYNC);
    server_unbarrier(&s.m, activate);
    server_active(&s.m, CONSOLE, 2);
    assert_eq!(s.write(BUF2, PARENT, b"y"), W_DONE);
    assert_eq!(s.write(OUT, PARENT, b"z"), W_DONE);
    server_unbarrier(&s.m, activate);
    assert_eq!(r.barrier(), 0, "never below zero");
    assert_eq!(server_barrier(&s.m, 0x99), 0, "a console with no ring");
    server_unbarrier(&s.m, 0);
    let outs: Vec<u32> = core::iter::from_fn(|| {
        let e = r.first().0?;
        r.consume(&e);
        Some(e.output)
    })
    .collect();
    assert_eq!(outs, [2, 2]);
}

#[test]
fn a_closed_slot_at_a_reused_console_address_is_not_the_new_ones() {
    let s = Srv::new();
    let old = s.ring();
    let tok = server_barrier(&s.m, CONSOLE);
    // console A goes (conhost disconnects; its server handle stays open for now), then console B
    // is allocated at A's address with another conhost
    server_console(&s.m, &s.owners, &s.generation, CONSOLE, SRV, false);
    assert!(!server_has(&s.m, CONSOLE), "A's closed slot is not found");
    assert_eq!(server_barrier(&s.m, CONSOLE), 0);
    server_console(&s.m, &s.owners, &s.generation, CONSOLE, 0x61, true);
    let b = s.m.ring(s.m.route(0x61).unwrap().slot as usize).unwrap();
    assert!(!server_has(&s.m, CONSOLE), "B not ready yet");
    assert!(server_ready(&s.m, CONSOLE));
    assert!(server_has(&s.m, CONSOLE));
    let tb = server_barrier(&s.m, CONSOLE);
    assert_eq!(b.barrier(), 1);
    // A's old request is cancelled: nothing lands on B
    server_unbarrier(&s.m, tok);
    assert_eq!(b.barrier(), 1);
    assert_eq!(old.barrier(), 0);
    server_unbarrier(&s.m, tb);
    assert_eq!(b.barrier(), 0);
}

#[test]
fn overlapped_handles_stay_on_the_request_path() {
    let s = Srv::new();
    assert_eq!(
        write_one(&s.m, BUF, Some(PARENT), Some(0), WRITE_FILE, Some(b"x")),
        W_NONE
    );
    assert_eq!(
        write_one(&s.m, BUF, Some(PARENT), Some(0x10), WRITE_FILE, Some(b"x")),
        W_DONE,
        "alertable"
    );
    assert_eq!(
        write_one(&s.m, BUF, Some(PARENT), Some(0x20), WRITE_FILE, Some(b"x")),
        W_DONE
    );
}

#[test]
fn forged_or_unaligned_positions_poison() {
    let (_m, r) = lone_ring(9);
    r.write(9, WRITE_FILE, 1, b"ok").unwrap();
    r.emeta(0).store(READ as u64 | 1 << 32, Ordering::Relaxed);
    assert_eq!(
        r.first(),
        (None, None),
        "a committed entry that is not a write"
    );
    assert!(r.poisoned());
    let (_m2, r2) = lone_ring(9);
    r2.a64(C_DRAINED).store(8, Ordering::Relaxed);
    r2.a64(W_RESERVE)
        .store((9u64 << 48) | 40, Ordering::Relaxed);
    assert_eq!(r2.first(), (None, None));
    assert!(r2.poisoned());
    let (_m3, r3) = lone_ring(9);
    r3.a64(W_RESERVE)
        .store((9u64 << 48) | (CAP as u64 - 8), Ordering::Relaxed);
    r3.a64(C_DRAINED).store(CAP as u64 - 8, Ordering::Relaxed);
    assert_eq!(
        r3.write(9, WRITE_FILE, 1, b"x"),
        Err(Refused::Gone),
        "an unaligned reservation"
    );
    assert!(r3.poisoned());
}

#[test]
fn disconnect_and_reuse_need_a_new_generation() {
    let s = Srv::new();
    let r = s.ring();
    let g0 = s.m.route(SRV).unwrap().generation;
    assert_eq!(s.write(BUF, PARENT, b"before"), W_DONE);
    server_console(&s.m, &s.owners, &s.generation, CONSOLE, SRV, false);
    assert!(r.closed());
    assert_eq!(
        s.write(BUF, PARENT, b"after"),
        W_NONE,
        "the request path, which fails as before"
    );
    assert_eq!(s.write(OUT, PARENT, b"after"), W_NONE);
    assert_eq!(
        drain(&r),
        [b"before".to_vec()],
        "what was committed is still handed over"
    );
    server_gone(&s.m, &s.owners, SRV);
    assert!(r.is_free());
    assert!(s.m.route(SRV).is_none());
    // a new console takes the slot with another generation
    server_console(&s.m, &s.owners, &s.generation, 0x50, 0x51, true);
    assert!(!r.ready(), "a new console starts on the request path");
    assert!(server_ready(&s.m, 0x50));
    let n = s.m.route(0x51).unwrap();
    assert_ne!(n.generation, g0);
    assert_eq!(
        s.write(BUF, PARENT, b"stale"),
        W_NONE,
        "an old buffer route"
    );
    assert_eq!(r.write(g0, WRITE_FILE, 1, b"stale"), Err(Refused::Gone));
}

#[test]
fn conhost_takes_entries_first_then_the_server() {
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    let mut f = Fake::new();
    for d in [&b"1"[..], b"2", b"3"] {
        assert_eq!(s.write(BUF, PARENT, d), W_DONE);
    }
    // ReadConsole after three writes that returned
    f.push(READ, b"rd");
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"1"));
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"2"));
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"3"));
    assert!(f.calls.is_empty(), "no server trip for the writes");
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), req(READ, b"rd"));
    assert_eq!(h.prev, Prev::Server);
    // its report goes to the server before anything else
    assert_eq!(s.write(BUF, PARENT, b"4"), W_DONE);
    assert_eq!(call(&mut h, &r, &mut f, 0x1234, 0, 4096), w(b"4"));
    assert_eq!(
        f.calls.last(),
        Some(&(0, 0x1234, 0)),
        "the report, as conhost made it"
    );
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), pending());
    assert!(r.sleeping());
    assert_eq!(
        f.calls.last().unwrap().0,
        1,
        "a ring item's report is a plain fetch"
    );
}

#[test]
fn a_request_after_a_concurrent_write_is_held_behind_it() {
    // the flush points: a read, a cursor or buffer query, a close, each queued at the server
    // just after a write that returned
    for code in [READ, GET_INFO, CLOSE] {
        let s = Srv::new();
        let r = s.ring();
        let mut h = s.host();
        let mut f = Fake::new();
        f.push(code, b"q");
        f.during = Some((r, h.generation, b"w1".to_vec()));
        assert_eq!(
            call(&mut h, &r, &mut f, 0, 0, 4096),
            w(b"w1"),
            "the write first"
        );
        assert!(h.stash.held);
        // a write after the request was fetched is concurrent with it: it waits
        assert_eq!(s.write(BUF, PARENT, b"w2"), W_DONE);
        assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), req(code, b"q"));
        assert_eq!(h.prev, Prev::Server);
        assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"w2"));
        assert_eq!(f.calls.len(), 2);
    }
}

#[test]
fn writes_of_an_exited_process_are_rendered_before_later_requests() {
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    let mut f = Fake::new();
    s.m.proc_set(CHILD, CONSOLE);
    assert_eq!(s.write(OUT, CHILD, b"bye"), W_DONE);
    s.m.proc_set(CHILD, 0);
    assert_eq!(s.write(OUT, CHILD, b"late"), W_NONE);
    f.push(GET_INFO, b"");
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"bye"));
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), req(GET_INFO, b""));
}

#[test]
fn doorbell_only_when_conhost_sleeps() {
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    let mut f = Fake::new();
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), pending());
    assert!(r.sleeping());
    assert_eq!(
        s.write(BUF, PARENT, b"a"),
        W_DONE_BELL,
        "the first write after it slept"
    );
    assert_eq!(s.write(BUF, PARENT, b"b"), W_DONE, "one doorbell per sleep");
    // the doorbell wakes conhost through the server: a 0-byte write it ignores
    f.push(WRITE_FILE, b"");
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"a"));
    assert!(!r.sleeping());
    assert_eq!(s.write(BUF, PARENT, b"c"), W_DONE, "awake: no doorbell");
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"b"));
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"c"));
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), req(WRITE_FILE, b""));
    // sleeping with an entry committed meanwhile: do not wait
    assert!(r.sleep());
    r.wake();
    assert_eq!(s.write(BUF, PARENT, b"d"), W_DONE);
    assert!(!r.sleep(), "an entry is there");
    assert!(!r.sleeping());
}

#[test]
fn an_entry_too_big_for_conhosts_buffer_is_delivered_again() {
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    let mut f = Fake::new();
    let big = std::vec![5u8; 6000];
    assert_eq!(s.write(BUF, PARENT, &big), W_DONE);
    let g = call(&mut h, &r, &mut f, 0, 0, 4096);
    assert_eq!((g.error, g.out_size), (STATUS_BUFFER_OVERFLOW, 6000));
    // conhost grows its buffer and asks again with status 0: not a report
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 8192), w(&big));
    assert!(f.calls.is_empty());
}

#[test]
fn the_servers_overflow_passes_through() {
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    let mut f = Fake::new();
    f.push(READ, &[3u8; 5000]);
    let g = call(&mut h, &r, &mut f, 0, 0, 4096);
    assert_eq!((g.error, g.out_size), (STATUS_BUFFER_OVERFLOW, 5000));
    assert!(!h.stash.held);
    assert_eq!(h.prev, Prev::None);
    assert_eq!(
        call(&mut h, &r, &mut f, 0, 0, 8192),
        req(READ, &[3u8; 5000])
    );
}

#[test]
fn a_held_reply_too_big_for_conhost_stays_held() {
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    let mut f = Fake::new();
    f.push(READ, &[4u8; 3000]);
    f.during = Some((r, h.generation, b"w".to_vec()));
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), w(b"w"));
    let g = call(&mut h, &r, &mut f, 0, 0, 1024);
    assert_eq!((g.error, g.out_size), (STATUS_BUFFER_OVERFLOW, 3000));
    assert!(h.stash.held);
    assert_eq!(
        call(&mut h, &r, &mut f, 0, 0, 4096),
        req(READ, &[4u8; 3000])
    );
    assert_eq!(f.calls.len(), 1);
}

#[test]
fn a_changed_input_signal_reaches_the_server_first() {
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    let mut f = Fake::new();
    assert_eq!(s.write(BUF, PARENT, b"a"), W_DONE);
    assert_eq!(call(&mut h, &r, &mut f, 0, 1, 4096), w(b"a"));
    assert_eq!(f.calls, [(1, 0, 1)], "the new signal went to the server");
    assert_eq!(s.write(BUF, PARENT, b"b"), W_DONE);
    assert_eq!(call(&mut h, &r, &mut f, 0, 1, 4096), w(b"b"));
    assert_eq!(f.calls.len(), 1, "an unchanged signal needs no trip");
}

#[test]
fn an_unclaimed_entry_is_passed_over_never_given_up() {
    let (_m, r) = lone_ring(6);
    // a writer reserved 32 bytes (3 of data) and stopped before its claim
    let res = r.a64(W_RESERVE);
    let a = res.load(Ordering::Relaxed) & POS_MASK;
    res.store((6u64 << 48) | (a + 32), Ordering::Relaxed);
    assert_eq!(r.write(6, WRITE_FILE, 1, b"later"), Ok(false));
    let (e, blocked) = r.first();
    assert_eq!(blocked, Some(a));
    let e = e.unwrap();
    assert_eq!(e.pos, a + 32);
    r.consume(&e);
    assert_eq!(r.drained(), a, "drained waits for the stopped writer");
    let mut h = Host::new();
    assert!(next_entry(&mut h, &r, 10).is_none());
    assert!(next_entry(&mut h, &r, 10 + STUCK_NS).is_none());
    assert_eq!(h.blocked, Some((a, u64::MAX)), "counted once as stuck");
    // it resumes: claim, copy, commit
    assert!(r.claim(a, ST_RESERVED, 3));
    assert_eq!(r.first(), (None, Some(a)));
    r.emeta(off_of(a))
        .store(WRITE_FILE as u64 | 1 << 32, Ordering::Relaxed);
    // SAFETY: the entry's data area.
    unsafe {
        core::ptr::copy_nonoverlapping(b"old".as_ptr(), r.data().add(off_of(a) + ENTRY_HDR), 3)
    };
    r.etag(off_of(a))
        .compare_exchange(
            tag(a, ST_RESERVED, 3),
            tag(a, ST_COMMITTED, 3),
            Ordering::AcqRel,
            Ordering::Relaxed,
        )
        .unwrap();
    assert_eq!(drain(&r), [b"old".to_vec()]);
    assert_eq!(r.drained(), r.end());
    assert!(next_entry(&mut h, &r, 0).is_none());
    assert_eq!(h.blocked, None);
}

#[test]
fn an_unclaimed_pad_is_passed_over_to_the_next_lap() {
    let (_m, r) = lone_ring(8);
    // an empty ring 64 bytes short of the tail
    let start = CAP as u64 - 64;
    r.a64(W_RESERVE)
        .store((8u64 << 48) | start, Ordering::Relaxed);
    r.a64(C_DRAINED).store(start, Ordering::Relaxed);
    // writer A needs 128 bytes: it reserves the 64-byte pad and its entry at the next lap's
    // start in one step, then stops before claiming either
    r.a64(W_RESERVE)
        .store((8u64 << 48) | (start + 64 + 128), Ordering::Relaxed);
    assert_eq!(r.write(8, WRITE_FILE, 1, b"b"), Ok(false));
    let (e, blocked) = r.first();
    assert_eq!((e.unwrap().pos, blocked), (CAP as u64 + 128, Some(start)));
    r.consume(&e.unwrap());
    assert_eq!(r.drained(), start);
    // A resumes
    assert!(r.claim(start, ST_PAD, 0));
    let a = CAP as u64;
    assert!(r.claim(a, ST_RESERVED, 100));
    r.emeta(0)
        .store(WRITE_FILE as u64 | 1 << 32, Ordering::Relaxed);
    r.etag(0)
        .compare_exchange(
            tag(a, ST_RESERVED, 100),
            tag(a, ST_COMMITTED, 100),
            Ordering::AcqRel,
            Ordering::Relaxed,
        )
        .unwrap();
    assert_eq!(drain(&r).len(), 1);
    assert_eq!(r.drained(), r.end());
    assert_eq!(r.end(), CAP as u64 + 128 + 32);
}

#[test]
fn hostile_headers_poison_the_slot_never_crash() {
    let (_m, r) = lone_ring(9);
    r.write(9, WRITE_FILE, 1, b"ok").unwrap();
    // a header naming its own position with a length past the area
    let p = r.end();
    r.a64(W_RESERVE)
        .store((9u64 << 48) | (p + 64), Ordering::Relaxed);
    r.etag(off_of(p))
        .store(tag(p, ST_COMMITTED, LEN_MASK), Ordering::Relaxed);
    let e = r.first().0.unwrap();
    r.consume(&e);
    assert_eq!(r.first(), (None, None));
    assert!(r.poisoned());
    assert_eq!(
        r.write(9, WRITE_FILE, 1, b"x"),
        Err(Refused::Gone),
        "every writer back to the request path"
    );

    let (_m2, r2) = lone_ring(9);
    r2.a64(W_RESERVE)
        .store((9u64 << 48) | (CAP as u64 * 2), Ordering::Relaxed);
    assert_eq!(r2.first(), (None, None), "a reservation past the ring");
    assert!(r2.poisoned());

    let (_m3, r3) = lone_ring(9);
    r3.a64(W_RESERVE).store(0x7777u64 << 48, Ordering::Relaxed);
    assert_eq!(r3.first(), (None, None), "another generation");
    assert!(r3.poisoned());

    let (_m4, r4) = lone_ring(9);
    // garbage that names no position, then an honest entry
    r4.a64(W_RESERVE)
        .store((9u64 << 48) | 64, Ordering::Relaxed);
    r4.etag(0).store(0xdead_beef, Ordering::Relaxed);
    r4.etag(32).store(u64::MAX, Ordering::Relaxed);
    assert_eq!(r4.write(9, WRITE_FILE, 1, b"z"), Ok(false));
    let (e, blocked) = r4.first();
    assert_eq!((e.unwrap().pos, blocked), (64, Some(0)));
    assert!(!r4.poisoned());
}

#[test]
fn a_slot_is_not_reused_under_a_stalled_writer() {
    let (_m, r) = lone_ring(11);
    // a writer of generation 11 passed its checks and stalls before its reservation
    r.a32(W_INFLIGHT).fetch_add(1, Ordering::SeqCst);
    assert!(!r.format(12, 0x50, 0x51), "the server takes another slot");
    assert!(r.is_free());
    assert_eq!(
        r.write(11, WRITE_FILE, 1, b"x"),
        Err(Refused::Gone),
        "its reservation fails"
    );
    r.a32(W_INFLIGHT).fetch_sub(1, Ordering::SeqCst);
    assert!(r.format(12, 0x50, 0x51));
    r.set_ready();
    assert_eq!(r.write(12, WRITE_FILE, 1, b"y"), Ok(false));
    assert_eq!(r.a32(W_INFLIGHT).load(Ordering::Relaxed), 0);

    let s = Srv::new();
    let first = s.m.route(SRV).unwrap().slot as usize;
    server_console(&s.m, &s.owners, &s.generation, CONSOLE, SRV, false);
    server_gone(&s.m, &s.owners, SRV);
    s.m.ring(first)
        .unwrap()
        .a32(W_INFLIGHT)
        .fetch_add(1, Ordering::SeqCst);
    server_console(&s.m, &s.owners, &s.generation, 0x50, 0x51, true);
    assert_ne!(s.m.route(0x51).unwrap().slot as usize, first);
}

#[test]
fn routes_survive_collisions_and_removal() {
    let s = Srv::new();
    for o in 0x1000..0x1000 + 600u64 {
        assert!(s.m.route_set(
            o,
            Some(Route {
                kind: kind::BUFFER,
                slot: 1,
                generation: 2,
                id: o as u32
            })
        ));
    }
    for o in (0x1000..0x1000 + 600u64).step_by(2) {
        assert!(s.m.route_set(o, None));
    }
    for o in 0x1000..0x1000 + 600u64 {
        let r = s.m.route(o);
        if o % 2 == 0 {
            assert_eq!(r, None);
        } else {
            assert_eq!(r.map(|r| r.id), Some(o as u32));
        }
    }
    assert!(!s.m.route_set(
        1,
        Some(Route {
            kind: kind::BUFFER,
            slot: 0,
            generation: 0,
            id: 0
        })
    ));
    assert_eq!(s.m.route(0), None);
}

/// Whether `sig` is blocked on this thread.
fn blocked(sig: i32) -> bool {
    let mut cur: libc::sigset_t = unsafe_zeroed();
    // SAFETY: a query of this thread's mask into a local.
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, core::ptr::null(), &mut cur);
        libc::sigismember(&cur, sig) == 1
    }
}

const ASYNC_SIGS: [i32; 6] = [
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGQUIT,
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGALRM,
];

fn mask_now() -> Vec<bool> {
    ASYNC_SIGS.iter().map(|&s| blocked(s)).collect()
}

/// `write_handle` as the FFI entry calls it, its Held checked clean after.
fn write_h(s: &Srv, access: u32, data: &[u8], bell: &mut dyn FnMut() -> u32) -> i32 {
    let mut held = Held::default();
    // SAFETY: a live Held.
    let r = unsafe {
        write_handle(
            &s.m,
            BUF,
            access,
            Some(PARENT),
            Some(OPTS),
            WRITE_FILE,
            Some(data),
            bell,
            &mut held,
        )
    };
    assert_eq!(held.masked, 0, "the mask is given back");
    assert!(held.inflight.is_null(), "inflight is given back");
    r
}

#[test]
fn a_handle_without_write_access_stays_on_the_request_path() {
    // The server's write handler asks FILE_WRITE_DATA; so does its ioctl handler
    // for WRITE_CONSOLE / WRITE_FILE (FILE_WRITE_ACCESS in the code)
    assert_eq!(
        crate::file::pipeio::code_access(WRITE_CONSOLE),
        FILE_WRITE_DATA
    );
    assert_eq!(
        crate::file::pipeio::code_access(WRITE_FILE),
        FILE_WRITE_DATA
    );
    let s = Srv::new();
    let r = s.ring();
    let mut no_bell = || -> u32 { panic!("no doorbell") };
    // CONOUT$ opened GENERIC_READ (FILE_GENERIC_READ), a duplicate with SYNCHRONIZE only
    for access in [0x0012_0089, 0x0010_0000, 0] {
        assert_eq!(
            write_h(&s, access, b"no", &mut no_bell),
            W_NONE,
            "{access:#x}"
        );
    }
    assert!(drain(&r).is_empty(), "nothing reached the ring");
    // FILE_GENERIC_WRITE, GENERIC_READ | GENERIC_WRITE as the server maps it
    for access in [0x0012_0116, 0x0012_019f] {
        assert_eq!(
            write_h(&s, access, b"yes", &mut no_bell),
            W_DONE,
            "{access:#x}"
        );
    }
    assert_eq!(drain(&r), std::vec![b"yes".to_vec(), b"yes".to_vec()]);
}

#[test]
fn the_doorbell_rings_with_signals_blocked_and_a_failed_one_rearms() {
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    let mut f = Fake::new();
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), pending());
    assert!(r.sleeping());
    let before = mask_now();
    // A thread cannot be ended between taking the flag and the doorbell
    let mut rung = 0;
    let mut bell = || {
        rung += 1;
        assert!(
            ASYNC_SIGS.iter().all(|&s| blocked(s)),
            "rung with signals blocked"
        );
        assert!(
            !blocked(libc::SIGBUS) && !blocked(libc::SIGSEGV),
            "faults stay deliverable"
        );
        0
    };
    assert_eq!(write_h(&s, FILE_WRITE_DATA, b"a", &mut bell), W_DONE);
    assert_eq!(write_h(&s, FILE_WRITE_DATA, b"b", &mut bell), W_DONE);
    assert_eq!(rung, 1, "one doorbell per sleep");
    assert!(!r.sleeping());
    assert_eq!(mask_now(), before, "the caller's mask is back");

    // a doorbell that failed (the handle closed meanwhile): the next writer rings again
    let s = Srv::new();
    let r = s.ring();
    let mut h = s.host();
    assert_eq!(call(&mut h, &r, &mut f, 0, 0, 4096), pending());
    let mut statuses = std::vec![0xC000_0008u32, 0];
    let mut bell = || statuses.remove(0);
    assert_eq!(write_h(&s, FILE_WRITE_DATA, b"c", &mut bell), W_DONE);
    assert!(r.sleeping(), "the flag is up again");
    assert_eq!(write_h(&s, FILE_WRITE_DATA, b"d", &mut bell), W_DONE);
    assert!(statuses.is_empty(), "the second writer rang");
    assert!(!r.sleeping());
    assert_eq!(mask_now(), before);
}

#[test]
fn concurrent_sleep_and_doorbell_never_lose_a_wake_up() {
    // conhost sleeps only when `sleep` says so and wakes only on a doorbell: a lost wake-up
    // shows as a sleep nobody ends
    let (_m, r) = lone_ring(4);
    const N: u32 = 20_000;
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        s.spawn(move || {
            for seq in 0..N {
                loop {
                    match r.write(4, WRITE_FILE, 1, &seq.to_le_bytes()) {
                        Ok(bell) => {
                            if bell {
                                tx.send(()).unwrap();
                            }
                            break;
                        }
                        Err(Refused::Full) => std::thread::yield_now(),
                        Err(e) => panic!("{e:?}"),
                    }
                }
                if seq % 64 == 0 {
                    std::thread::yield_now();
                }
            }
        });
        let mut next = 0u32;
        let mut sleeps = 0u32;
        while next != N {
            while let (Some(e), _) = r.first() {
                let mut b = [0u8; 4];
                r.read(&e, &mut b);
                r.consume(&e);
                assert_eq!(u32::from_le_bytes(b), next);
                next += 1;
            }
            if next != N && r.sleep() {
                sleeps += 1;
                rx.recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap_or_else(|_| panic!("lost wake-up at {next} after {sleeps} sleeps"));
                r.wake();
            }
        }
    });
    assert!(!r.poisoned());
}

#[test]
fn a_fault_inside_a_write_gives_back_the_mask_and_inflight() {
    // A SIGBUS in the copy (a truncated ring file) longjmps to the
    // glue's __TRY with signals blocked and this thread counted in `inflight`; its __EXCEPT calls
    // vmm_conring_fault. The state is noted exactly as write_handle and Ring::write_held note it.
    let (_m, r) = lone_ring(6);
    let before = mask_now();
    let mut held = Held::default();
    // SAFETY: a live Held.
    unsafe { block_signals(&mut held) };
    assert!(ASYNC_SIGS.iter().all(|&s| blocked(s)));
    let inflight = r.a32(W_INFLIGHT);
    inflight.fetch_add(1, Ordering::SeqCst);
    note_inflight(&mut held, inflight);
    // ... the fault, then the glue's __EXCEPT:
    // SAFETY: the write's Held.
    unsafe { vmm_conring_fault(&mut held) };
    assert_eq!(mask_now(), before, "signals are let in again");
    assert_eq!(
        inflight.load(Ordering::SeqCst),
        0,
        "the slot can be reformatted"
    );
    assert_eq!((held.masked, held.inflight.is_null()), (0, true));
    // a fault before anything was held (the bounce copy of a bad pointer), or twice: nothing
    // SAFETY: as above; a null Held is refused.
    unsafe {
        vmm_conring_fault(&mut held);
        vmm_conring_fault(core::ptr::null_mut());
    }
    assert_eq!(inflight.load(Ordering::SeqCst), 0);
    assert_eq!(mask_now(), before);
    assert!(r.format(7, 0x10, 0x11), "nothing holds the slot");
}

#[test]
fn held_matches_the_c_glue() {
    // struct vmm_conring_held in engine/nt/vmmate_nt.h: sigset_t, uint32_t, a pointer
    let sig = core::mem::size_of::<libc::sigset_t>();
    assert_eq!(core::mem::offset_of!(Held, masked), sig);
    assert_eq!(
        core::mem::offset_of!(Held, inflight),
        (sig + 4).next_multiple_of(8)
    );
}

/// CON2: the ring's real objects (sealed memfds here, POSIX shm objects on
/// macOS). A process holding a client's descriptors tries to resize the data object and the header
/// object, to write the header object (a writable mapping, mprotect, a read-write reopen, write(2),
/// a store through its read-only mapping) while a writer and conhost move 20,000 entries through
/// the client's mappings: every attempt fails, nothing is lost, reordered or poisoned.
#[test]
fn an_attacker_with_the_client_descriptors_cannot_resize_or_rewrite_the_ring() {
    use crate::shmobj::tests::{dup, try_resize, try_write};
    let (srv, hdr_fd, data_fd) = server_create(77, 1).expect("objects");
    let owners = [const { AtomicU64::new(0) }; SLOTS];
    let generation = AtomicU32::new(1);
    server_console(&srv, &owners, &generation, CONSOLE, SRV, true);
    assert!(server_ready(&srv, CONSOLE));
    // SAFETY: the client gets copies of the server's descriptors (closed by client_map).
    let c = unsafe { client_map(dup(hdr_fd), dup(data_fd), 77) }.expect("client mapping");
    // SAFETY: a wrong start time is another server's objects.
    assert!(unsafe { client_map(dup(hdr_fd), dup(data_fd), 78) }.is_none());
    let route = c.route(SRV).expect("the server's route, read by a client");
    let (slot, g) = (route.slot as usize, route.generation);
    let r = c.ring(slot).unwrap();
    assert!(r.usable(g));
    let (ah, ad) = (dup(hdr_fd), dup(data_fd));
    const N: u32 = 20_000;
    let done = AtomicBool::new(false);
    let attempts = std::thread::scope(|s| {
        s.spawn(|| {
            for seq in 0..N {
                let mut d = std::vec![0x5au8; 4 + (seq as usize * 37) % 300];
                d[..4].copy_from_slice(&seq.to_le_bytes());
                let t0 = std::time::Instant::now();
                loop {
                    match r.write(g, WRITE_FILE, 1, &d) {
                        Ok(_) => break,
                        Err(Refused::Full) => std::thread::yield_now(),
                        Err(e) => panic!("{e:?}"),
                    }
                    // the reader died or stalled: fail, never hang
                    assert!(t0.elapsed().as_secs() < 30, "writer stuck at {seq}");
                }
            }
        });
        let reader = s.spawn(|| {
            let mut last = std::time::Instant::now();
            let mut next = 0u32;
            while next != N {
                assert!(last.elapsed().as_secs() < 30, "stalled at {next}");
                let (Some(e), _) = r.first() else {
                    std::thread::yield_now();
                    continue;
                };
                last = std::time::Instant::now();
                let mut b = std::vec![0u8; e.len as usize];
                r.read(&e, &mut b);
                r.consume(&e);
                assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), next);
                assert_eq!(b.len(), 4 + (next as usize * 37) % 300, "torn entry");
                assert!(b[4..].iter().all(|&x| x == 0x5a), "torn entry");
                next += 1;
            }
            done.store(true, Ordering::Release);
        });
        // a bounded attack while the entries move (one fork: a store through the mapping)
        let mut n = 0;
        for round in 0..20 {
            if done.load(Ordering::Acquire) || reader.is_finished() {
                break;
            }
            n += try_resize(ad, DATA_SIZE) + try_resize(ah, HDR_SIZE);
            n += try_write(ah, c.base, HDR_SIZE, round == 0);
        }
        n
    });
    assert!(attempts > 0);
    assert!(done.load(Ordering::Acquire));
    assert_eq!(r.drained(), r.end());
    assert!(!r.poisoned() && r.usable(g) && c.valid(77));
    assert_eq!(c.route(SRV), Some(route), "the routing table changed");
    // SAFETY: the test's descriptors.
    unsafe {
        libc::close(ah);
        libc::close(ad);
    }
}

#[test]
fn the_header_object_holds_every_server_word() {
    // The server's line sits in the header object, on 16 KiB pages
    assert!(HDR_SIZE.is_multiple_of(PAGE) && DATA_SIZE.is_multiple_of(PAGE));
    const { assert!(S_READY + 4 <= SRV_LINE && SRV_OFF + SLOTS * SRV_LINE <= HDR_SIZE) };
    const { assert!(REGION_OFF + REGIONS * 8 <= SRV_OFF) };
    let (h, d, m) = two_buffers();
    let r = m.ring(SLOTS - 1).unwrap();
    assert!(r.format(9, CONSOLE, SRV));
    r.set_ready();
    r.barrier_add(1);
    // the server's words are in the header object, the slot's own page keeps none of them
    let srv_line = SRV_OFF + (SLOTS - 1) * SRV_LINE;
    // SAFETY: inside the buffer.
    unsafe {
        assert_eq!(*(h.p.add(srv_line + S_MAGIC) as *const u32), SLOT_LIVE);
        assert_eq!(*(h.p.add(srv_line + S_GEN) as *const u32), 9);
        assert_eq!(*(h.p.add(srv_line + S_READY) as *const u32), 1);
        assert_eq!(*(h.p.add(srv_line + S_BARRIER) as *const u32), 1);
        let page = d.p.add((SLOTS - 1) * SLOT_SIZE);
        assert!((0..W_RESERVE).all(|i| *page.add(i) == 0));
    }
}

/// Poison is written by conhost and writable by any process; the
/// server's ordering decisions (queue a data write, raise a barrier) never read it.
#[test]
fn a_poisoned_slot_still_queues_and_takes_barriers_server_side() {
    let s = Srv::new();
    let r = s.ring();
    assert!(server_has(&s.m, CONSOLE));
    r.poison();
    assert!(
        !r.usable(s.m.route(SRV).unwrap().generation),
        "writers leave a poisoned ring"
    );
    assert!(
        server_has(&s.m, CONSOLE),
        "the server still queues data writes"
    );
    let token = server_barrier(&s.m, CONSOLE);
    assert_ne!(token, 0, "and still raises the barrier");
    assert_eq!(r.barrier(), 1);
    server_unbarrier(&s.m, token);
    assert_eq!(r.barrier(), 0);
}

/// CON2 hand-off: a descriptor the server did not send (an older server, the switch off there)
/// leaves the ring off, and the other one is closed, never leaked.
#[test]
fn a_missing_descriptor_leaves_the_ring_off() {
    use crate::shmobj::tests::dup;
    let (_m, hdr_fd, data_fd) = server_create(5, 1).expect("objects");
    // In a forked child, where no other test's thread can take a closed number, so "closed" is
    // exactly "the number is free". In this process a sibling's descriptor may take it at once,
    // and its identity tells nothing: macOS's fstat gives every POSIX shm object and socket
    // st_dev 0 and st_ino 0 (XNU pshm_stat, soo_stat). The child makes only system calls and
    // reports by its exit status: 1x client_map mapped case x, 2x case x's descriptor is open.
    // SAFETY: the child runs plain system calls on its own copies and leaves with _exit.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        for (i, (h, d)) in [(hdr_fd, -1), (-1, data_fd), (-1, -1)]
            .into_iter()
            .enumerate()
        {
            // SAFETY: plain fcntl, client_map on the child's own copies (it closes them).
            unsafe {
                let h = if h >= 0 {
                    libc::fcntl(h, libc::F_DUPFD_CLOEXEC, 0)
                } else {
                    -1
                };
                let d = if d >= 0 {
                    libc::fcntl(d, libc::F_DUPFD_CLOEXEC, 0)
                } else {
                    -1
                };
                let kept = h.max(d);
                if client_map(h, d, 5).is_some() {
                    libc::_exit(10 + i as i32);
                }
                if kept >= 0 && libc::fcntl(kept, libc::F_GETFD) >= 0 {
                    libc::_exit(20 + i as i32);
                }
            }
        }
        // SAFETY: leaving the child.
        unsafe { libc::_exit(0) };
    }
    assert!(pid > 0, "fork");
    let mut status = 0;
    // SAFETY: waits for exactly this child.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(libc::WIFEXITED(status), "child status {status:#x}");
    match libc::WEXITSTATUS(status) {
        0 => {}
        c @ 10..=12 => panic!("case {}: a missing descriptor mapped the ring", c - 10),
        c @ 20..=22 => panic!("case {}: descriptor leaked", c - 20),
        c => panic!("child exit {c}"),
    }
    // the header object handed as the data object (or the reverse) is refused: too small, or
    // read-only where a writable mapping is needed
    // SAFETY: as above.
    assert!(unsafe { client_map(dup(data_fd), dup(hdr_fd), 5) }.is_none());
    // SAFETY: switch off in this test process: nothing mapped, both closed.
    assert_eq!(unsafe { vmm_conring_map(dup(hdr_fd), dup(data_fd), 5) }, 0);
}

#[test]
fn host_locked_waiter_stays_outside_signals_held() {
    let _serial = crate::obj::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    static SAW_OUTSIDE: AtomicBool = AtomicBool::new(false);
    static ENTERED: AtomicBool = AtomicBool::new(false);
    static RAN: AtomicBool = AtomicBool::new(false);
    extern "C" fn on_usr2(_: i32) {
        if !crate::sync::signals::inside() {
            SAW_OUTSIDE.store(true, Ordering::Release);
        }
    }
    struct SigGuard(libc::sigaction);
    impl Drop for SigGuard {
        fn drop(&mut self) {
            // SAFETY: restores the SIGUSR2 handler saved before the test.
            unsafe { libc::sigaction(libc::SIGUSR2, &self.0, core::ptr::null_mut()) };
        }
    }
    // SAFETY: plain C data; zeroed is valid.
    let mut old: libc::sigaction = unsafe { core::mem::zeroed() };
    // SAFETY: installs an async-signal-safe SIGUSR2 handler; SigGuard restores `old`.
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = on_usr2 as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        assert_eq!(libc::sigaction(libc::SIGUSR2, &sa, &mut old), 0);
    }
    let _sig = SigGuard(old);

    assert!(
        HOST_LOCK
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok(),
        "HOST_LOCK was already held"
    );
    SAW_OUTSIDE.store(false, Ordering::Release);
    ENTERED.store(false, Ordering::Release);
    RAN.store(false, Ordering::Release);

    let (tx, rx) = std::sync::mpsc::channel::<usize>();
    let t = std::thread::spawn(move || {
        // SAFETY: plain libc call.
        tx.send(unsafe { libc::pthread_self() } as usize).unwrap();
        ENTERED.store(true, Ordering::Release);
        host_locked(|h| {
            let _ = h.handle;
            RAN.store(true, Ordering::Release);
        });
    });
    let pt = rx.recv().unwrap() as libc::pthread_t;
    while !ENTERED.load(Ordering::Acquire) {
        std::hint::spin_loop();
    }
    // Give the waiter time to enter host_locked before signalling, so a signal before entry
    // cannot mask a waiter stuck inside signals::Held.
    std::thread::sleep(std::time::Duration::from_millis(20));
    SAW_OUTSIDE.store(false, Ordering::Release);

    let start = std::time::Instant::now();
    while !SAW_OUTSIDE.load(Ordering::Acquire)
        && start.elapsed() < std::time::Duration::from_secs(10)
    {
        // SAFETY: `pt` stays alive until HOST_LOCK is released and `t` is joined below.
        unsafe { libc::pthread_kill(pt, libc::SIGUSR2) };
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let saw_outside = SAW_OUTSIDE.load(Ordering::Acquire);
    HOST_LOCK.store(false, Ordering::Release);
    t.join().unwrap();

    assert!(
        saw_outside,
        "waiter in host_locked was never observed outside signals::Held within 10 s"
    );
    assert!(
        RAN.load(Ordering::Acquire),
        "waiter never acquired HOST_LOCK"
    );
}
