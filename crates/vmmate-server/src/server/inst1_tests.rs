// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! INST1 part 2 (docs/designs/inst1-install-path.md §8): deferred closes against the real
//! registry (D: dclose.rs in the process, dq.rs in the server), and the spin that keeps its
//! budget through a burst (S: `AdaptiveSpin`).
//!
//! [`send`] is one request end to end without the ring's transport: what client.rs `call` does
//! around a request (`DClose::before` / `after`) and what mod.rs `handle_message` does in front
//! of `Reg::dispatch` (`dq::slot_of`, then `dq::prelude`: the server's own code, not a copy).

use super::dq;
use super::reg::*;
use super::tests::{new_reg, objattr};
use crate::dclose::{self, DClose, Verdict, ctr};
use crate::proto::*;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

const INVALID_HANDLE: u32 = 0xc000_0008;
const NOT_CLOSABLE: u32 = 0xc000_0235;
const CI: u32 = OBJ_CASE_INSENSITIVE | OBJ_OPENIF;
const BASE: &str = "\\Registry\\Machine\\Software\\DQ";

/// A ring header (the slots are in it).
struct Hdr(Vec<u64>);
impl Hdr {
    fn new() -> Hdr {
        let h = Hdr(vec![0u64; HEADER_SIZE / 8]);
        h.ring().a32(H_FEATURES).store(HF_DCLOSE, Ordering::Relaxed);
        h
    }
    fn ring(&self) -> Ring {
        Ring {
            base: self.0.as_ptr() as *mut u8,
        }
    }
}

/// A process: its Windows and Unix ids and, when it defers, its dclose state.
struct Client<'a> {
    pid: u32,
    unix: u32,
    d: Option<&'a DClose>,
    ring: Ring,
}

impl<'a> Client<'a> {
    fn sync(pid: u32, ring: Ring) -> Client<'a> {
        Client {
            pid,
            unix: pid + 1000,
            d: None,
            ring,
        }
    }
    fn deferring(pid: u32, ring: Ring, d: &'a DClose) -> Client<'a> {
        assert!(d.enable(&ring, pid + 1000, pid));
        Client {
            pid,
            unix: pid + 1000,
            d: Some(d),
            ring,
        }
    }
}

type Rep = (u32, [u8; 64], Vec<u8>);

fn send(
    reg: &Mutex<Reg>,
    c: &Client,
    op: u32,
    fields: &[(usize, u32)],
    data: &[u8],
    extra: &[u8],
) -> Rep {
    let mut fixed = [0u8; 64];
    for &(o, v) in fields {
        put32(&mut fixed, o, v);
    }
    // client.rs call: dq_describe, DClose::before
    let oa = (matches!(op, OP_CREATE_KEY | OP_LOAD_REGISTRY) && data.len() >= 16)
        .then(|| (get32(data, 0).unwrap(), get32(data, 4).unwrap()));
    let q = dclose::describe(op, &fixed, oa);
    if let Some(d) = c.d
        && let Verdict::Local(status) = d.before(&c.ring, &q, true)
    {
        let mut f = [0u8; 64];
        put32(&mut f, 0, status);
        return (status, f, Vec::new());
    }
    let word = c.d.map_or(0, |d| d.publish_word(&c.ring));
    // mod.rs serve_channel and handle_message
    let mut reg = reg.lock().unwrap();
    let slot = dq::slot_of(c.ring, word, c.unix, c.pid).expect("the process's own slot");
    reg.proc_mut(c.pid).unix_pid = c.unix;
    dq::prelude(&mut reg, c.ring, slot, c.pid, op, &fixed, extra);
    let tok = (op == OP_RESTORE_KEY).then(restore_token);
    let ctx = Ctx {
        pid: c.pid,
        wow64: false,
        token: tok.as_ref(),
        reply_max: 4096,
    };
    let mut rep = Reply::default();
    let f = reg.dispatch(op, &ctx, &fixed, data, extra, &mut rep);
    drop(reg);
    let status = get32(&f, 0).unwrap();
    if let Some(d) = c.d {
        d.after(&q, Some((status, &f)));
    }
    (status, f, rep.data)
}

/// What a restore sends (the file's status, then its content): a small Wine text tree.
fn restore_file() -> Vec<u8> {
    let mut x = 0u32.to_le_bytes().to_vec();
    x.extend_from_slice(
        b"WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n[Sub] 1700000000\n\"v\"=\"restored\"\n",
    );
    x
}

/// The token a restore needs (the bridge sends the caller's; SeRestorePrivilege enabled).
fn restore_token() -> super::sec::Token {
    super::sec::Token {
        user: super::sec::builtin_sid(544),
        privs: vec![(
            super::sec::SE_RESTORE_PRIVILEGE,
            0,
            super::sec::SE_PRIVILEGE_ENABLED,
        )],
        ..super::sec::Token::default()
    }
}

fn name(s: &str) -> Vec<u8> {
    u16s_bytes(&w(s))
}
fn create(reg: &Mutex<Reg>, c: &Client, root: u32, path: &str, attr: u32) -> Rep {
    send(
        reg,
        c,
        OP_CREATE_KEY,
        &[(12, KEY_ALL_ACCESS)],
        &objattr(root, CI | attr, path, None),
        &[],
    )
}
fn open(reg: &Mutex<Reg>, c: &Client, parent: u32, path: &str) -> Rep {
    send(
        reg,
        c,
        OP_OPEN_KEY,
        &[
            (12, parent),
            (16, KEY_ALL_ACCESS),
            (20, OBJ_CASE_INSENSITIVE),
        ],
        &name(path),
        &[],
    )
}
fn close(reg: &Mutex<Reg>, c: &Client, h: u32) -> u32 {
    send(reg, c, OP_CLOSE_HANDLE, &[(12, h)], &[], &[]).0
}
fn set(reg: &Mutex<Reg>, c: &Client, h: u32, value: &str, data: &[u8]) -> u32 {
    let n = name(value);
    let mut d = n.clone();
    d.extend_from_slice(data);
    send(
        reg,
        c,
        OP_SET_KEY_VALUE,
        &[(12, h), (16, 3), (20, n.len() as u32)],
        &d,
        &[],
    )
    .0
}
fn get(reg: &Mutex<Reg>, c: &Client, h: u32, value: &str) -> Rep {
    send(reg, c, OP_GET_KEY_VALUE, &[(12, h)], &name(value), &[])
}
/// A duplicate of `src`'s handle `h` into `dst`, asked by `c` (the bridge adds the two pids).
fn dup(reg: &Mutex<Reg>, c: &Client, src: u32, h: u32, dst: u32, attr: u32, options: u32) -> Rep {
    let mut x = Vec::new();
    for v in [src, dst, 0] {
        x.extend_from_slice(&v.to_le_bytes());
    }
    send(
        reg,
        c,
        OP_DUP_HANDLE,
        &[(16, h), (24, 0x20019), (28, attr), (32, options)],
        &[],
        &x,
    )
}
fn info(reg: &Mutex<Reg>, c: &Client, h: u32) -> Rep {
    send(reg, c, OP_GET_OBJECT_INFO, &[(12, h)], &[], &[])
}
fn ping(reg: &Mutex<Reg>, c: &Client) {
    assert_eq!(send(reg, c, OP_PING, &[], &[], &[]).0, 0);
}
/// The handles the server has for `pid` (values, with their access and flag bits).
fn table(reg: &Mutex<Reg>, pid: u32) -> Vec<(u32, u32)> {
    let reg = reg.lock().unwrap();
    reg.procs.get(&pid).map_or(Vec::new(), |p| {
        p.handles
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.map(|e| (native_handle(i as u32), e.access)))
            .collect()
    })
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 24) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n.max(1)
    }
    fn pick(&mut self, v: &[u32]) -> Option<u32> {
        (!v.is_empty()).then(|| v[self.below(v.len() as u32) as usize])
    }
}

/// The same random script of opens, creates, sets, queries, closes, double closes, uses after
/// a close, duplicates (in the process, between the two processes, with and without closing the
/// source), set_handle_info, deletes and object queries, run once with every close a request
/// and once with deferral in both processes: every status and every reply either process sees
/// is the same at every step, and so are the handle tables and the registry at the end.
#[test]
fn a_random_script_reads_the_same_with_and_without_deferral() {
    // (foreign: the script includes duplicates across the two processes; the first one that
    // changes a deferring process's table ends deferral for that process, so the count of
    // deferred closes is checked on the scripts without them)
    for (seed, foreign) in [0x9e37_79b9_7f4a_7c15u64, 3, 0xdead_beef_0bad_f00d]
        .into_iter()
        .flat_map(|s| [(s, false), (s, true)])
    {
        let (hdr_a, hdr_b) = (Hdr::new(), Hdr::new());
        let (ra, rb) = (Mutex::new(new_reg()), Mutex::new(new_reg()));
        let dqs = [DClose::new(), DClose::new()];
        let a = [
            Client::sync(0x40, hdr_a.ring()),
            Client::sync(0x44, hdr_a.ring()),
        ];
        let b = [
            Client::deferring(0x40, hdr_b.ring(), &dqs[0]),
            Client::deferring(0x44, hdr_b.ring(), &dqs[1]),
        ];
        let mut rng = Rng(seed);
        // the program's handle variables per process: closed ones stay (stale values get used)
        let mut held: [Vec<u32>; 2] = [Vec::new(), Vec::new()];
        let both =
            |p: usize, op: u32, fields: &[(usize, u32)], data: &[u8], extra: &[u8], step: u32| {
                let x = send(&ra, &a[p], op, fields, data, extra);
                let y = send(&rb, &b[p], op, fields, data, extra);
                assert_eq!(
                    (x.0, &x.1[8..], &x.2),
                    (y.0, &y.1[8..], &y.2),
                    "seed {seed:#x} step {step} process {p} op {op} fields {fields:x?}"
                );
                x
            };
        assert_eq!(
            both(
                0,
                OP_CREATE_KEY,
                &[(12, KEY_ALL_ACCESS)],
                &objattr(0, CI, BASE, None),
                &[],
                0
            )
            .0,
            0
        );
        let restore_file = restore_file();
        for step in 1..6000u32 {
            let p = rng.below(2) as usize;
            let other = 1 - p;
            let (pid, opid) = (a[p].pid, a[other].pid);
            let h = rng.pick(&held[p]).unwrap_or(0);
            let path = format!("{BASE}\\k{}", rng.below(6));
            let op = match rng.below(30) {
                18 | 19 if !foreign => 16,
                o => o,
            };
            let made = match op {
                26..=29 => {
                    // an installer's component: create, set, close
                    let r = both(
                        p,
                        OP_CREATE_KEY,
                        &[(12, KEY_ALL_ACCESS)],
                        &objattr(0, CI, &path, None),
                        &[],
                        step,
                    );
                    let k = get32(&r.1, 8).unwrap_or(0);
                    let n = name("Path");
                    let mut d = n.clone();
                    d.extend_from_slice(&step.to_le_bytes());
                    both(
                        p,
                        OP_SET_KEY_VALUE,
                        &[(12, k), (16, 1), (20, n.len() as u32)],
                        &d,
                        &[],
                        step,
                    );
                    both(p, OP_CLOSE_HANDLE, &[(12, k)], &[], &[], step);
                    if rng.below(4) == 0 {
                        // a stale variable the program may use again
                        Some(k)
                    } else {
                        None
                    }
                }
                0 | 1 => {
                    let attr = if rng.below(8) == 0 { OBJ_INHERIT } else { 0 };
                    let r = both(
                        p,
                        OP_CREATE_KEY,
                        &[(12, KEY_ALL_ACCESS)],
                        &objattr(0, CI | attr, &path, None),
                        &[],
                        step,
                    );
                    get32(&r.1, 8)
                }
                2 | 3 => {
                    let r = both(
                        p,
                        OP_OPEN_KEY,
                        &[(16, KEY_ALL_ACCESS), (20, OBJ_CASE_INSENSITIVE)],
                        &name(&path),
                        &[],
                        step,
                    );
                    get32(&r.1, 8)
                }
                4 => {
                    let n = format!("sub{}", rng.below(3));
                    let r = both(
                        p,
                        OP_OPEN_KEY,
                        &[(12, h), (16, KEY_ALL_ACCESS), (20, OBJ_CASE_INSENSITIVE)],
                        &name(&n),
                        &[],
                        step,
                    );
                    get32(&r.1, 8)
                }
                5 => {
                    let n = format!("sub{}", rng.below(3));
                    let r = both(
                        p,
                        OP_CREATE_KEY,
                        &[(12, KEY_ALL_ACCESS)],
                        &objattr(h, CI, &n, None),
                        &[],
                        step,
                    );
                    get32(&r.1, 8)
                }
                6 | 7 => {
                    let n = name(&format!("v{}", rng.below(3)));
                    let mut d = n.clone();
                    d.extend_from_slice(&step.to_le_bytes());
                    both(
                        p,
                        OP_SET_KEY_VALUE,
                        &[(12, h), (16, 4), (20, n.len() as u32)],
                        &d,
                        &[],
                        step,
                    );
                    None
                }
                8 => {
                    both(
                        p,
                        OP_GET_KEY_VALUE,
                        &[(12, h)],
                        &name(&format!("v{}", rng.below(3))),
                        &[],
                        step,
                    );
                    None
                }
                9 => {
                    let index = [0, 1, u32::MAX][rng.below(3) as usize];
                    both(p, OP_ENUM_KEY, &[(12, h), (16, index)], &[], &[], step);
                    None
                }
                10..=14 => {
                    both(p, OP_CLOSE_HANDLE, &[(12, h)], &[], &[], step);
                    None
                }
                15 => {
                    // a double close, back to back
                    both(p, OP_CLOSE_HANDLE, &[(12, h)], &[], &[], step);
                    both(p, OP_CLOSE_HANDLE, &[(12, h)], &[], &[], step);
                    None
                }
                16 | 17 => {
                    // a duplicate inside the process
                    let options = [0, 2, 1, 3][rng.below(4) as usize];
                    let attr = if rng.below(6) == 0 { OBJ_INHERIT } else { 0 };
                    let mut x = Vec::new();
                    for v in [pid, pid, 0] {
                        x.extend_from_slice(&v.to_le_bytes());
                    }
                    let r = both(
                        p,
                        OP_DUP_HANDLE,
                        &[(16, h), (24, 0x20019), (28, attr), (32, options)],
                        &[],
                        &x,
                        step,
                    );
                    get32(&r.1, 8)
                }
                18 | 19 => {
                    // a duplicate from the other process's handles, into this one or into it
                    let src = rng.pick(&held[other]).unwrap_or(0);
                    let into_other = rng.below(3) == 0;
                    let options = [2, 2, 3, 1][rng.below(4) as usize];
                    let mut x = Vec::new();
                    for v in [opid, if into_other { opid } else { pid }, 0] {
                        x.extend_from_slice(&v.to_le_bytes());
                    }
                    let r = both(
                        p,
                        OP_DUP_HANDLE,
                        &[(16, src), (24, 0x20019), (32, options)],
                        &[],
                        &x,
                        step,
                    );
                    let made = get32(&r.1, 8).filter(|&m| m != 0);
                    if let (true, Some(m)) = (into_other, made) {
                        // the other process learns the value and uses it like any handle
                        held[other].push(m);
                        None
                    } else {
                        made
                    }
                }
                20 => {
                    let (mask, flags) = [(2, 2), (2, 0), (1, 1), (3, 0)][rng.below(4) as usize];
                    both(
                        p,
                        OP_SET_HANDLE_INFO,
                        &[(12, h), (16, flags), (20, mask)],
                        &[],
                        &[],
                        step,
                    );
                    None
                }
                21 => {
                    if rng.below(4) == 0 {
                        both(p, OP_DELETE_KEY, &[(12, h)], &[], &[], step);
                    }
                    None
                }
                22 => {
                    both(p, OP_GET_OBJECT_INFO, &[(12, h)], &[], &[], step);
                    None
                }
                23 => {
                    both(p, OP_GET_OBJECT_NAME, &[(12, h)], &[], &[], step);
                    None
                }
                24 => {
                    let h2 = rng.pick(&held[p]).unwrap_or(0);
                    both(
                        p,
                        OP_COMPARE_OBJECTS,
                        &[(12, h), (16, h2)],
                        &[],
                        &[0u8; 8],
                        step,
                    );
                    None
                }
                25 if rng.below(2) == 0 => {
                    // a restore that is not forced counts the open handles below its key: a
                    // close another process deferred must be done first
                    let rp = rng.below(2) as usize;
                    let target = format!("{BASE}\\r{}", rng.below(3));
                    // the other process opens and closes a key below it first
                    let r = both(
                        1 - rp,
                        OP_CREATE_KEY,
                        &[(12, KEY_ALL_ACCESS)],
                        &objattr(0, CI, &format!("{target}\\c"), None),
                        &[],
                        step,
                    );
                    let c = get32(&r.1, 8).unwrap_or(0);
                    both(1 - rp, OP_CLOSE_HANDLE, &[(12, c)], &[], &[], step);
                    let r = both(
                        rp,
                        OP_CREATE_KEY,
                        &[(12, KEY_ALL_ACCESS)],
                        &objattr(0, CI, &target, None),
                        &[],
                        step,
                    );
                    let k = get32(&r.1, 8).unwrap_or(0);
                    both(
                        rp,
                        OP_RESTORE_KEY,
                        &[(12, k), (24, 0)],
                        &[],
                        &restore_file,
                        step,
                    );
                    both(rp, OP_CLOSE_HANDLE, &[(12, k)], &[], &[], step);
                    None
                }
                25 => {
                    // a key below a restore target, opened and closed (the close deferred)
                    let r = both(
                        p,
                        OP_CREATE_KEY,
                        &[(12, KEY_ALL_ACCESS)],
                        &objattr(0, CI, &format!("{BASE}\\r{}\\c", rng.below(3)), None),
                        &[],
                        step,
                    );
                    let k = get32(&r.1, 8).unwrap_or(0);
                    both(p, OP_CLOSE_HANDLE, &[(12, k)], &[], &[], step);
                    None
                }
                _ => {
                    both(p, OP_FLUSH_KEY, &[(12, h)], &[], &[], step);
                    None
                }
            };
            if let Some(m) = made.filter(|&m| m != 0) {
                held[p].push(m);
            }
            if held[p].len() > 48 {
                held[p].remove(0);
            }
        }
        // what every handle variable names at the end, live or stale
        for (p, vars) in held.iter().enumerate() {
            for &h in vars {
                both(p, OP_GET_OBJECT_NAME, &[(12, h)], &[], &[], u32::MAX);
                both(p, OP_GET_OBJECT_INFO, &[(12, h)], &[], &[], u32::MAX);
            }
        }
        // the deferring processes go idle: the ping empties their slots
        for (c, d) in b.iter().zip(&dqs) {
            ping(&rb, c);
            assert!(!d.pending(&hdr_b.ring()));
        }
        for pid in [0x40, 0x44] {
            assert_eq!(
                table(&ra, pid),
                table(&rb, pid),
                "seed {seed:#x} table of {pid:#x}"
            );
        }
        let dump = |reg: &Mutex<Reg>, c: &Client| {
            let h = get32(&open(reg, c, 0, "\\Registry\\Machine\\Software").1, 8).unwrap();
            let reg = reg.lock().unwrap();
            let key = reg.procs[&c.pid].handles[native_index(h).unwrap() as usize]
                .unwrap()
                .key;
            reg.save_all_subkeys(key)
        };
        let (ta, tb) = (dump(&ra, &a[0]), dump(&rb, &b[0]));
        assert!(ta.len() > 200, "the script left keys and values");
        assert!(ta == tb, "seed {seed:#x}: the registries differ");
        // and the deferring arm did defer, answer second closes itself, and fall back
        let n = |c: usize| dqs[0].count(c) + dqs[1].count(c);
        if foreign {
            // both processes stopped deferring at the first change of their tables
            assert!(n(ctr::DSYNC) > 300, "seed {seed:#x}: {}", n(ctr::DSYNC));
            assert_eq!(dqs[0].slot_word() + dqs[1].slot_word(), 0);
        } else {
            assert!(
                n(ctr::DCLOSE) > 300,
                "seed {seed:#x}: deferred {}",
                n(ctr::DCLOSE)
            );
            assert!(n(ctr::DINVAL) > 20 && n(ctr::DSYNC) > 100 && n(ctr::DFLUSH) > 100);
        }
    }
}

/// Requirement 1: close h (answered here), flush it with another request, open until the
/// server hands the value out again, close the new handle: it closes.
#[test]
fn a_reused_handle_value_closes_again() {
    let hdr = Hdr::new();
    let reg = Mutex::new(new_reg());
    let d = DClose::new();
    let c = Client::deferring(0x40, hdr.ring(), &d);
    assert_eq!(create(&reg, &c, 0, BASE, 0).0, 0);
    let (st, f, _) = create(&reg, &c, 0, &format!("{BASE}\\a"), 0);
    let h = get32(&f, 8).unwrap();
    assert!(st == 0 && h != 0);
    assert_eq!(close(&reg, &c, h), 0);
    // answered here: the server still has the handle, the slot has its value
    assert!(table(&reg, 0x40).iter().any(|e| e.0 == h));
    assert!(d.queued(&hdr.ring(), h));
    // still queued: a second close is invalid, and nothing was sent for either
    assert_eq!(close(&reg, &c, h), INVALID_HANDLE);
    assert_eq!(
        [
            d.count(ctr::DCLOSE),
            d.count(ctr::DINVAL),
            d.count(ctr::DSYNC)
        ],
        [1, 1, 0]
    );
    // any other request carries the close in front of it
    assert_eq!(get(&reg, &c, 0, "x").0, INVALID_HANDLE);
    assert!(!table(&reg, 0x40).iter().any(|e| e.0 == h));
    assert!(!d.queued(&hdr.ring(), h));
    // after the flush a close of the value is a request, answered by the server
    assert_eq!(close(&reg, &c, h), INVALID_HANDLE);
    assert_eq!(d.count(ctr::DSYNC), 1);
    // open until the server reuses the value
    let mut reused = None;
    for _ in 0..8 {
        let (st, f, _) = open(&reg, &c, 0, &format!("{BASE}\\a"));
        assert_eq!(st, 0);
        if get32(&f, 8) == Some(h) {
            reused = Some(h);
            break;
        }
    }
    let h2 = reused.expect("the lowest free index is handed out again");
    assert_eq!(set(&reg, &c, h2, "v", &[1, 2, 3, 4]), 0);
    // the new handle closes (deferred like the first), exactly once
    assert_eq!(close(&reg, &c, h2), 0);
    assert_eq!(close(&reg, &c, h2), INVALID_HANDLE);
    ping(&reg, &c);
    assert!(!table(&reg, 0x40).iter().any(|e| e.0 == h2));
    assert_eq!(close(&reg, &c, h2), INVALID_HANDLE);
    assert_eq!(d.count(ctr::DCLOSE), 2);
}

/// Requirement 2: what the process reads on a handle whose close is queued. The mirror's guard
/// (ffi.rs `vmm_regfast_call`) asks `queued`; the request that follows a miss finds the handle gone.
#[test]
fn a_queued_handle_is_closed_for_every_later_request_of_the_process() {
    let hdr = Hdr::new();
    let reg = Mutex::new(new_reg());
    let d = DClose::new();
    let c = Client::deferring(0x40, hdr.ring(), &d);
    assert_eq!(create(&reg, &c, 0, BASE, 0).0, 0);
    let fields = |h| vec![(12usize, h)];
    for op in [
        OP_OPEN_KEY,
        OP_DELETE_KEY,
        OP_FLUSH_KEY,
        OP_ENUM_KEY,
        OP_SET_KEY_VALUE,
        OP_GET_KEY_VALUE,
        OP_ENUM_KEY_VALUE,
        OP_DELETE_KEY_VALUE,
        OP_SAVE_REGISTRY,
        OP_SET_REGISTRY_NOTIFICATION,
        OP_RENAME_KEY,
        OP_CLOSE_HANDLE,
        OP_SET_HANDLE_INFO,
        OP_SET_OBJECT_PERMANENCE,
        OP_GET_OBJECT_INFO,
        OP_GET_OBJECT_NAME,
        OP_GET_OBJECT_TYPE,
        OP_GET_SECURITY_OBJECT,
        OP_COMPARE_OBJECTS,
    ] {
        let h = get32(&create(&reg, &c, 0, &format!("{BASE}\\q"), 0).1, 8).unwrap();
        assert_eq!(close(&reg, &c, h), 0, "op {op}");
        assert!(d.queued(&hdr.ring(), h));
        let (st, _, _) = send(&reg, &c, op, &fields(h), &[], &[0u8; 12]);
        if op == OP_CLOSE_HANDLE {
            // the second close is answered here: nothing was sent, the value still waits
            assert_eq!(st, INVALID_HANDLE);
            assert!(d.queued(&hdr.ring(), h));
            ping(&reg, &c);
        } else if op != OP_SAVE_REGISTRY {
            // (a save asks for the token before it looks at the handle)
            assert_eq!(st, INVALID_HANDLE, "op {op}");
        }
        // whatever the request was, the close was done in front of it
        assert!(!table(&reg, 0x40).iter().any(|e| e.0 == h), "op {op}");
        assert!(!d.queued(&hdr.ring(), h));
    }
    // as a create's root, a duplicate's source
    let h = get32(&create(&reg, &c, 0, &format!("{BASE}\\q"), 0).1, 8).unwrap();
    assert_eq!(close(&reg, &c, h), 0);
    assert_eq!(create(&reg, &c, h, "below", 0).0, INVALID_HANDLE);
    let h = get32(&create(&reg, &c, 0, &format!("{BASE}\\q"), 0).1, 8).unwrap();
    assert_eq!(close(&reg, &c, h), 0);
    assert_eq!(dup(&reg, &c, 0x40, h, 0x40, 0, 2).0, INVALID_HANDLE);
}

/// Requirement 4: no other process can see that a close is late. A duplicate from a handle
/// whose close is queued fails; handle counts are the synchronous ones; a handle another
/// process closed is not answered "closed" here afterwards.
#[test]
fn other_processes_never_see_a_late_close() {
    let hdr = Hdr::new();
    let reg = Mutex::new(new_reg());
    let d = DClose::new();
    let p = Client::deferring(0x40, hdr.ring(), &d);
    let other = Client::sync(0x44, hdr.ring());
    assert_eq!(create(&reg, &p, 0, BASE, 0).0, 0);
    let path = format!("{BASE}\\x");
    let mine = get32(&create(&reg, &other, 0, &path, 0).1, 8).unwrap();
    let count = |reg: &Mutex<Reg>| get32(&info(reg, &other, mine).1, 16).unwrap();
    assert_eq!(count(&reg), 1);
    let h = get32(&open(&reg, &p, 0, &path).1, 8).unwrap();
    assert_eq!(count(&reg), 2);
    assert_eq!(close(&reg, &p, h), 0);
    assert!(d.queued(&hdr.ring(), h), "deferred, nothing sent");
    // the other process asks for the key's handle count: the queued close is done first
    assert_eq!(count(&reg), 1);
    assert!(!d.queued(&hdr.ring(), h));
    // a duplicate FROM the deferring process of a value whose close is queued
    let h = get32(&open(&reg, &p, 0, &path).1, 8).unwrap();
    assert_eq!(close(&reg, &p, h), 0);
    assert!(d.queued(&hdr.ring(), h));
    assert_eq!(dup(&reg, &other, 0x40, h, 0x44, 0, 2).0, INVALID_HANDLE);
    assert!(table(&reg, 0x40).iter().all(|e| e.0 != h));
    // a duplicate INTO it must not get a value that is still queued
    let h = get32(&open(&reg, &p, 0, &path).1, 8).unwrap();
    assert_eq!(close(&reg, &p, h), 0);
    let (st, f, _) = dup(&reg, &other, 0x44, mine, 0x40, 0, 2);
    let given = get32(&f, 8).unwrap();
    assert_eq!(
        (st, given),
        (0, h),
        "the freed value is the lowest free one"
    );
    // the deferring process uses and closes the handle it was given: a request (not its own
    // open), and it succeeds; the stale value was not left in the slot to close it later
    assert_eq!(set(&reg, &p, given, "v", &[1]), 0);
    assert!(!d.pending(&hdr.ring()));
    assert_eq!(close(&reg, &p, given), 0);
    assert_eq!(d.count(ctr::DSYNC), 1);
    // another process closes this one's handle (DUPLICATE_CLOSE_SOURCE): its own close
    // afterwards is the server's answer, not a local "closed"
    let h = get32(&open(&reg, &p, 0, &path).1, 8).unwrap();
    assert_eq!(dup(&reg, &other, 0x40, h, 0x44, 0, 3).0, 0);
    assert_eq!(close(&reg, &p, h), INVALID_HANDLE);
    assert!(!d.pending(&hdr.ring()));
    // and since another process changed its table it defers nothing again: what it opens
    // closes with a request (the server takes nothing more from its slot)
    let h = get32(&open(&reg, &p, 0, &path).1, 8).unwrap();
    assert_eq!(close(&reg, &p, h), 0);
    assert!(!d.queued(&hdr.ring(), h));
    assert!(table(&reg, 0x40).iter().all(|e| e.0 != h));
    // a child's inheritance reads the parent's table: the queue goes first
    let d2 = DClose::new();
    let q = Client::deferring(0x50, hdr.ring(), &d2);
    let h = get32(&open(&reg, &q, 0, &path).1, 8).unwrap();
    assert_eq!(close(&reg, &q, h), 0);
    assert!(d2.queued(&hdr.ring(), h));
    let mut x = Vec::new();
    for v in [0x50u32, 0x58, u32::MAX] {
        x.extend_from_slice(&v.to_le_bytes());
    }
    send(&reg, &other, OP_INHERIT, &[], &[], &x);
    assert!(!d2.queued(&hdr.ring(), h));
    assert!(table(&reg, 0x50).iter().all(|e| e.0 != h));
}

/// A restore that is not forced refuses a key with open handles below it, so another
/// process's deferred close of such a handle is done in front of the restore, which then succeeds
/// as it does against the synchronous server; a handle still open below refuses it in both.
#[test]
fn a_restore_sees_no_late_close() {
    let hdr = Hdr::new();
    let reg = Mutex::new(new_reg());
    let d = DClose::new();
    let p = Client::deferring(0x40, hdr.ring(), &d);
    let other = Client::sync(0x44, hdr.ring());
    assert_eq!(create(&reg, &p, 0, BASE, 0).0, 0);
    let target = format!("{BASE}\\r");
    let t = get32(&create(&reg, &other, 0, &target, 0).1, 8).unwrap();
    let c = get32(&create(&reg, &p, 0, &format!("{target}\\c"), 0).1, 8).unwrap();
    let restore = |reg: &Mutex<Reg>| {
        send(
            reg,
            &other,
            OP_RESTORE_KEY,
            &[(12, t), (24, 0)],
            &[],
            &restore_file(),
        )
        .0
    };
    // a handle open below: refused, as on Windows
    assert_eq!(restore(&reg), 0xc000_0121, "STATUS_CANNOT_DELETE");
    // closed (deferred in P): the restore must not see it
    assert_eq!(close(&reg, &p, c), 0);
    assert!(d.queued(&hdr.ring(), c), "deferred, nothing sent");
    assert_eq!(restore(&reg), 0);
    assert!(!d.queued(&hdr.ring(), c));
    let (st, f, data) = get(
        &reg,
        &other,
        get32(&open(&reg, &other, 0, &format!("{target}\\Sub")).1, 8).unwrap(),
        "v",
    );
    let _ = f;
    assert_eq!(st, 0);
    assert!(!data.is_empty());
}

/// A slot is freed on every way a process can end. A process that never sends a
/// request never claims one; one that claimed it and was registered is freed when the server
/// sees it exit; one that claimed it and died before its first request reached the server is
/// found by the idle sweep, which watches the owner (here: already gone) and frees the slot.
/// A hundred of each leave every slot free and the next process gets one.
#[test]
fn slots_are_freed_on_every_way_out() {
    let hdr = Hdr::new();
    let ring = hdr.ring();
    let reg = Mutex::new(new_reg());
    let owned = |ring: Ring| {
        (0..DQ_SLOTS)
            .filter(|&s| ring.dq32(s, DQ_OWNER).load(Ordering::SeqCst) != 0)
            .count()
    };
    // never a request: no slot
    for i in 0..100u32 {
        let d = DClose::new();
        assert!(d.enable(&ring, 5000 + i, 0x1000 + i));
        assert_eq!(d.slot_word(), 0);
    }
    assert_eq!(owned(ring), 0);
    // one request, then exit: the server frees the slot (mod.rs process_exit)
    for i in 0..100u32 {
        let d = DClose::new();
        let c = Client::deferring(0x2000 + 4 * i, ring, &d);
        ping(&reg, &c);
        assert_ne!(d.slot_word(), 0);
        let mut reg = reg.lock().unwrap();
        reg.process_gone(c.pid);
        dq::exit(&mut reg, ring, c.unix);
        assert_eq!(d.count(ctr::DNOSLOT), 0, "process {i}");
    }
    assert_eq!(owned(ring), 0);
    // the slot claimed, the process gone before its first request reached the server: the
    // idle sweep names the slot once, the caller finds the owner gone and frees it
    for round in 0..5u32 {
        let ds: Vec<DClose> = (0..20).map(|_| DClose::new()).collect();
        for (i, d) in ds.iter().enumerate() {
            let unix = 90_000 + round * 100 + i as u32;
            assert!(d.enable(&ring, unix, 0x9000 + unix));
            let q = dclose::describe(OP_PING, &[0u8; 64], None);
            assert_eq!(d.before(&ring, &q, true), Verdict::Send);
            assert_ne!(d.slot_word(), 0);
        }
        let mut reg = reg.lock().unwrap();
        let unknown = dq::sweep(&mut reg, ring);
        assert_eq!(unknown.count_ones(), 20);
        // a second sweep names nothing: each owner is watched once
        assert_eq!(dq::sweep(&mut reg, ring), 0);
        assert!(!dq::idle_work(&reg, ring));
        for s in 0..DQ_SLOTS {
            if unknown & 1 << s != 0 {
                let owner = ring.dq32(s, DQ_OWNER).load(Ordering::SeqCst);
                assert_eq!(dq::exit(&mut reg, ring, owner), 1 << s);
            }
        }
        assert_eq!(reg.dq_watched, [0; DQ_SLOTS]);
        assert_eq!((reg.dq_dead, reg.dq_seen), (0, 0));
    }
    assert_eq!(owned(ring), 0);
    // a slot the sweep looked at, given back by its claimer (another thread of it published
    // first) and claimed by another process, is looked at again
    {
        let a = DClose::new();
        assert!(a.enable(&ring, 95_001, 0x9501));
        let q = dclose::describe(OP_PING, &[0u8; 64], None);
        assert_eq!(a.before(&ring, &q, true), Verdict::Send);
        let s = a.slot_word() as usize - 1;
        let mut reg = reg.lock().unwrap();
        assert_eq!(dq::sweep(&mut reg, ring), 1 << s);
        // the give-back (dclose.rs `slot`, the claim's Err arm)
        ring.dq32(s, DQ_WINPID).store(0, Ordering::SeqCst);
        ring.dq32(s, DQ_OWNER).store(0, Ordering::SeqCst);
        let b = DClose::new();
        assert!(b.enable(&ring, 95_002, 0x9502));
        assert_eq!(b.before(&ring, &q, true), Verdict::Send);
        assert_eq!(b.slot_word() as usize - 1, s);
        assert!(dq::idle_work(&reg, ring));
        assert_eq!(dq::sweep(&mut reg, ring), 1 << s);
        assert_eq!(dq::exit(&mut reg, ring, 95_002), 1 << s);
        assert_eq!(reg.dq_watched[s], 0);
    }
    assert_eq!(owned(ring), 0);
    // and the next process claims a slot
    let d = DClose::new();
    let c = Client::deferring(0x60, ring, &d);
    ping(&reg, &c);
    assert_ne!(d.slot_word(), 0);
    assert_eq!(d.count(ctr::DNOSLOT), 0);
}

/// The idle sweep does the closes of every slot a request has named (the same code mod.rs
/// runs before the server sleeps).
#[test]
fn the_idle_sweep_does_the_waiting_closes() {
    let hdr = Hdr::new();
    let ring = hdr.ring();
    let reg = Mutex::new(new_reg());
    let d = DClose::new();
    let p = Client::deferring(0x40, ring, &d);
    assert_eq!(create(&reg, &p, 0, BASE, 0).0, 0);
    let h = get32(&open(&reg, &p, 0, BASE).1, 8).unwrap();
    assert_eq!(close(&reg, &p, h), 0);
    assert!(d.queued(&ring, h));
    {
        let mut reg = reg.lock().unwrap();
        assert!(dq::idle_work(&reg, ring));
        assert_eq!(
            dq::sweep(&mut reg, ring),
            0,
            "a known owner is not watched again"
        );
    }
    assert!(!d.queued(&ring, h));
    assert!(table(&reg, 0x40).iter().all(|e| e.0 != h));
}

/// Review order (c): after another process's request has changed this process's table, the
/// server takes nothing from its slot again (not in front of the process's own requests, not
/// in front of another process's, not when it goes idle), so a close stored after the mark is
/// always there for its own thread to take back and send; the request that made the mark took
/// what was stored before it.
#[test]
fn a_changed_process_s_slot_is_never_taken_again() {
    let hdr = Hdr::new();
    let ring = hdr.ring();
    let reg = Mutex::new(new_reg());
    let d = DClose::new();
    let p = Client::deferring(0x40, ring, &d);
    let other = Client::sync(0x44, ring);
    assert_eq!(create(&reg, &p, 0, BASE, 0).0, 0);
    let path = format!("{BASE}\\y");
    let mine = get32(&create(&reg, &other, 0, &path, 0).1, 8).unwrap();
    let a = get32(&open(&reg, &p, 0, &path).1, 8).unwrap();
    let b = get32(&open(&reg, &p, 0, &path).1, 8).unwrap();
    // a's close is stored before the mark: the marking request does it first
    assert_eq!(close(&reg, &p, a), 0);
    let s = d.slot_word() as usize - 1;
    let (st, f, _) = dup(&reg, &other, 0x44, mine, 0x40, 0, 2);
    // a was closed in front of the duplicate: the duplicate got its value, the lowest free
    assert_eq!((st, get32(&f, 8)), (0, Some(a)));
    assert!(reg.lock().unwrap().dq_dead & 1 << s != 0);
    // b's value lands after the mark and after that request's scan (its thread has not yet
    // re-read the mark): nothing takes it
    ring.dq32(s, DQ_VALUES).store(b, Ordering::SeqCst);
    ring.dq32(s, DQ_COUNT).fetch_add(1, Ordering::SeqCst);
    {
        let mut reg = reg.lock().unwrap();
        assert_eq!(dq::apply(&mut reg, ring, s, 0x40), (0, 0));
        assert_eq!(dq::apply_all(&mut reg, ring), (0, 0));
    }
    let _ = info(&reg, &other, mine);
    ping(&reg, &p);
    assert_eq!(ring.dq32(s, DQ_VALUES).load(Ordering::SeqCst), b);
    assert!(table(&reg, 0x40).iter().any(|e| e.0 == b));
    // a second change to the same table does not revive the slot either
    let (st, _, _) = dup(&reg, &other, 0x44, mine, 0x40, 0, 2);
    assert_eq!(st, 0);
    assert_eq!(ring.dq32(s, DQ_VALUES).load(Ordering::SeqCst), b);
    // b's thread takes its value back and sends the close
    assert_eq!(
        ring.dq32(s, DQ_VALUES)
            .compare_exchange(b, 0, Ordering::SeqCst, Ordering::SeqCst),
        Ok(b)
    );
    assert_eq!(close(&reg, &p, b), 0);
    // the slot is free again only when the process is gone
    assert_eq!(dq::release(ring, p.unix), 1 << s);
}

/// Requirement 5: the slot's content is the client's to write. The server refuses a slot that
/// is not the sender's, closes only in the sender's own table, exactly as a close request
/// would, survives any count, and frees everything at exit.
#[test]
fn the_server_bounds_what_a_slot_can_do() {
    let hdr = Hdr::new();
    let ring = hdr.ring();
    let reg = Mutex::new(new_reg());
    let d = DClose::new();
    let p = Client::deferring(0x40, ring, &d);
    let other = Client::sync(0x44, ring);
    assert_eq!(create(&reg, &p, 0, BASE, 0).0, 0);
    let h = get32(&open(&reg, &p, 0, BASE).1, 8).unwrap();
    assert_eq!(close(&reg, &p, h), 0);
    let s = d.slot_word() as usize - 1;
    // the channel's slot word: none, the sender's own, anything else is refused
    assert_eq!(dq::slot_of(ring, 0, p.unix, p.pid), Ok(None));
    assert_eq!(dq::slot_of(ring, s as u32 + 1, p.unix, p.pid), Ok(Some(s)));
    for (word, unix, pid) in [
        (DQ_SLOTS as u32 + 1, p.unix, p.pid),
        (u32::MAX, p.unix, p.pid),
        (s as u32 + 1, other.unix, other.pid),
        (s as u32 + 1, p.unix, other.pid),
        (s as u32 + 1, other.unix, p.pid),
        (s as u32 + 2, p.unix, p.pid),
    ] {
        assert_eq!(
            dq::slot_of(ring, word, unix, pid),
            Err(()),
            "{word} {unix} {pid}"
        );
    }
    ping(&reg, &p);
    // hostile content: values of another process's table, of no table, the local range, a
    // protected handle, the same value twice, and a count that is a lie
    let _first = open(&reg, &other, 0, BASE);
    let theirs = get32(&open(&reg, &other, 0, BASE).1, 8).unwrap();
    let kept = get32(&open(&reg, &p, 0, BASE).1, 8).unwrap();
    let guarded = get32(&open(&reg, &p, 0, BASE).1, 8).unwrap();
    assert_eq!(
        send(
            &reg,
            &p,
            OP_SET_HANDLE_INFO,
            &[(12, guarded), (16, 2), (20, 2)],
            &[],
            &[]
        )
        .0,
        0
    );
    assert_ne!(theirs, guarded);
    let before = (table(&reg, 0x40), table(&reg, 0x44));
    let junk = [
        0xdead_beef,
        4,
        native_handle(crate::local::LOCAL_BASE + 5),
        guarded,
        native_handle(900),
        native_handle(900),
        u32::MAX,
        HANDLE_END,
    ];
    for (i, v) in junk.iter().enumerate() {
        ring.dq32(s, DQ_VALUES + 4 * i).store(*v, Ordering::SeqCst);
    }
    ring.dq32(s, DQ_COUNT).store(u32::MAX, Ordering::SeqCst);
    assert_eq!(dq::apply(&mut reg.lock().unwrap(), ring, s, 0x40), (0, 8));
    assert_eq!((table(&reg, 0x40), table(&reg, 0x44)), before);
    // a count of zero with values present: the client's own loss (they wait), no harm
    ring.dq32(s, DQ_COUNT).store(0, Ordering::SeqCst);
    ring.dq32(s, DQ_VALUES).store(kept, Ordering::SeqCst);
    assert_eq!(dq::apply(&mut reg.lock().unwrap(), ring, s, 0x40), (0, 0));
    ring.dq32(s, DQ_COUNT).store(1, Ordering::SeqCst);
    // a value that names a handle in both tables closes the sender's only
    assert_eq!(kept, theirs, "both tables use the lowest free index");
    assert_eq!(dq::apply(&mut reg.lock().unwrap(), ring, s, 0x40), (1, 0));
    assert!(table(&reg, 0x40).iter().all(|e| e.0 != kept));
    assert!(table(&reg, 0x44).iter().any(|e| e.0 == theirs));
    // a protected handle in the slot stays open, as its close request would leave it
    assert_eq!(close(&reg, &p, guarded), NOT_CLOSABLE);
    // apply_all trusts a slot only for the process the server knows under that Unix pid
    ring.dq32(s, DQ_VALUES).store(theirs, Ordering::SeqCst);
    ring.dq32(s, DQ_COUNT).store(1, Ordering::SeqCst);
    ring.dq32(s, DQ_WINPID).store(0x44, Ordering::SeqCst);
    assert_eq!(dq::apply_all(&mut reg.lock().unwrap(), ring), (0, 0));
    assert!(table(&reg, 0x44).iter().any(|e| e.0 == theirs));
    ring.dq32(s, DQ_WINPID).store(0x40, Ordering::SeqCst);
    assert_eq!(dq::apply_all(&mut reg.lock().unwrap(), ring), (0, 1));
    // exit: the slot is free and empty, and only that process's
    ring.dq32(s, DQ_VALUES + 4).store(guarded, Ordering::SeqCst);
    ring.dq32(s, DQ_COUNT).store(1, Ordering::SeqCst);
    assert_eq!(dq::release(ring, 0), 0);
    assert_eq!(dq::release(ring, other.unix), 0);
    assert_eq!(dq::release(ring, p.unix), 1 << s);
    assert!(
        hdr.0[DQ_BASE / 8..(DQ_BASE + DQ_SLOT_SIZE) / 8]
            .iter()
            .enumerate()
            .all(|(i, &w)| w == 0 || i == DQ_FOREIGN / 8)
    );
    assert_eq!(ring.dq32(s, DQ_OWNER).load(Ordering::SeqCst), 0);
    reg.lock().unwrap().process_gone(0x40);
    assert!(table(&reg, 0x40).is_empty());
}

/// Several threads of one process open, write, close and close again while another thread
/// sends requests on long-lived handles: no request ever finds a handle closed that the
/// program holds, every deferred close is done once, and at the end the server has exactly
/// the handles the program still holds.
#[test]
fn threads_close_and_open_while_another_sends_requests() {
    const CLOSERS: u32 = 3;
    const ROUNDS: u32 = 1500;
    let hdr = Hdr::new();
    let ring = hdr.ring();
    let reg = Mutex::new(new_reg());
    let d = DClose::new();
    let p = Client::deferring(0x40, ring, &d);
    let (st, f, _) = create(&reg, &p, 0, BASE, 0);
    let base = get32(&f, 8).unwrap();
    assert_eq!(st, 0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    // the sender's requests so far. Each closer waits once for SENDS more of them, closer t at
    // round ROUNDS * (t + 1) / (CLOSERS + 1), so the requests run while the other closers close
    // and open handles whatever the scheduler does: the registry mutex is not fair, and on a
    // loaded host the closers could otherwise finish before the sender had made any (`n > 10`
    // failed so on a 4-CPU pregate)
    const SENDS: u32 = 11;
    let sent = std::sync::atomic::AtomicU32::new(0);
    // creates share the gate; a close and its second close hold it alone, so no other thread can
    // be handed the value in between (which would make the second close close that thread's
    // handle, with or without deferral: the program's race, not the server's)
    let gate = std::sync::RwLock::new(());
    let kept: Vec<u32> = std::thread::scope(|sc| {
        let (reg, p, stop, gate, sent) = (&reg, &p, &stop, &gate, &sent);
        let closers: Vec<_> = (0..CLOSERS)
            .map(|t| {
                sc.spawn(move || {
                    // a closer that fails stops the sender, so the test fails instead of hanging
                    struct StopOnPanic<'a>(&'a std::sync::atomic::AtomicBool);
                    impl Drop for StopOnPanic<'_> {
                        fn drop(&mut self) {
                            if std::thread::panicking() {
                                self.0.store(true, Ordering::Release);
                            }
                        }
                    }
                    let _g = StopOnPanic(stop);
                    let path = format!("{BASE}\\t{t}");
                    let mut keep = Vec::new();
                    for round in 0..ROUNDS {
                        if round == ROUNDS * (t + 1) / (CLOSERS + 1) {
                            // holding neither the gate nor the registry: the sender goes on
                            let from = sent.load(Ordering::Acquire);
                            let since = std::time::Instant::now();
                            while sent.load(Ordering::Acquire) < from + SENDS {
                                assert!(
                                    !stop.load(Ordering::Acquire)
                                        && since.elapsed() < std::time::Duration::from_secs(120),
                                    "thread {t}: the sender stopped, or made no {SENDS} requests in 120 s"
                                );
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                        }
                        let (st, f, _) = {
                            let _r = gate.read().unwrap();
                            create(reg, p, 0, &path, 0)
                        };
                        let h = get32(&f, 8).unwrap();
                        assert!((st == 0 || st == 0x4000_0000) && h != 0, "{st:#x}");
                        // the handle is this thread's until it closes it: nobody's late close
                        // may take it away
                        assert_eq!(
                            set(reg, p, h, "v", &round.to_le_bytes()),
                            0,
                            "thread {t} round {round}"
                        );
                        if round % 97 == 0 {
                            keep.push(h);
                            continue;
                        }
                        if round % 5 != 0 {
                            assert_eq!(close(reg, p, h), 0, "thread {t} round {round}");
                            continue;
                        }
                        // a second close: invalid, here (still queued) or at the server (the
                        // slot was emptied in front of another thread's request); no create
                        // runs in between, so the value cannot belong to anybody else
                        let _w = gate.write().unwrap();
                        assert_eq!(close(reg, p, h), 0, "thread {t} round {round}");
                        let st = close(reg, p, h);
                        assert_eq!(st, INVALID_HANDLE, "thread {t} round {round}: {st:#x}");
                    }
                    keep
                })
            })
            .collect();
        let sender = sc.spawn(move || {
            let (st, f, _) = create(reg, p, 0, &format!("{BASE}\\long"), 0);
            let h = get32(&f, 8).unwrap();
            assert_eq!(st, 0);
            let mut n = 0u32;
            while !stop.load(Ordering::Acquire) {
                assert_eq!(set(reg, p, h, "n", &n.to_le_bytes()), 0);
                let (st, _, data) = get(reg, p, h, "n");
                assert_eq!((st, &data[..]), (0, &n.to_le_bytes()[..]));
                assert_eq!(info(reg, p, h).0, 0);
                n += 1;
                sent.store(n, Ordering::Release);
                // (the registry mutex is not fair: a sender that takes it back at once starves
                // the closers, and under qemu the test then runs for many minutes)
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
            assert!(n >= SENDS, "{n} requests");
            h
        });
        let mut kept: Vec<u32> = closers
            .into_iter()
            .flat_map(|c| c.join().unwrap())
            .collect();
        stop.store(true, Ordering::Release);
        kept.push(sender.join().unwrap());
        kept.push(base);
        kept
    });
    // a value is handed out again only after its deferred close was applied (no thread's set
    // above ever found its own handle closed). Idle now: the ping empties the slot.
    ping(&reg, &p);
    assert!(!d.pending(&ring));
    let mut have: Vec<u32> = table(&reg, 0x40).iter().map(|e| e.0).collect();
    let mut want = kept.clone();
    have.sort_unstable();
    want.sort_unstable();
    assert_eq!(
        have, want,
        "the server holds exactly what the program holds"
    );
    for h in kept {
        assert_eq!(info(&reg, &p, h).0, 0);
    }
    let closes = CLOSERS as u64 * (ROUNDS as u64 - (ROUNDS as u64).div_ceil(97));
    // every first close was answered here or sent; the rest of the sent ones are second closes
    assert!(d.count(ctr::DCLOSE) <= closes);
    assert!(d.count(ctr::DCLOSE) + d.count(ctr::DSYNC) >= closes);
    assert!(
        d.count(ctr::DCLOSE) > closes / 2,
        "most closes were deferred: {}",
        d.count(ctr::DCLOSE)
    );
}

// ------------------------------------------------------------------ S: the burst spin

use super::{AdaptiveSpin, burst_spin_on};
const CAP: u64 = 50_000;

/// One burst as mod.rs `run` sees it: a first request long after the last reply, then `more`
/// requests `gap` ns after each reply (caught when the budget covers the gap, else the spin ran
/// out first and the request woke the server), then nothing: the spin runs out. Returns how
/// many of the later requests found the server spinning.
fn burst(a: &mut AdaptiveSpin, gap: u64, more: u32) -> u32 {
    let mut caught = 0;
    a.arrived(5_000_000);
    for _ in 0..more {
        if a.budget(CAP) > gap {
            a.arrived(gap);
            a.caught(gap);
            caught += 1;
        } else {
            a.missed(CAP);
            a.arrived(gap);
        }
    }
    a.missed(CAP);
    caught
}

#[test]
fn spin_keeps_its_budget_from_one_burst_to_the_next() {
    // today: once lone requests have halved the budget to the floor (start-up, any idle
    // stretch), bursts of two requests 10 us apart never raise it again: nothing is caught
    // under the gap, and only a catch grows the budget
    let mut old = AdaptiveSpin::new();
    for _ in 0..12 {
        old.missed(CAP);
    }
    let caught: u32 = (0..200).map(|_| burst(&mut old, 10_000, 1)).sum();
    assert_eq!(caught, 0);
    assert_eq!(old.budget(CAP), AdaptiveSpin::FLOOR_NS);
    // S: from the floor, the first burst teaches the gap, and every later one is caught
    let mut s = AdaptiveSpin::with_bursts(true);
    for _ in 0..12 {
        s.arrived(5_000_000);
        s.missed(CAP);
    }
    assert_eq!(s.budget(CAP), AdaptiveSpin::FLOOR_NS);
    assert_eq!(burst(&mut s, 10_000, 1), 0);
    assert_eq!(
        s.budget(CAP),
        20_000,
        "twice the gap, kept through the long gap"
    );
    for i in 0..200 {
        assert_eq!(burst(&mut s, 10_000, 1), 1, "burst {i}");
        assert!(
            (20_000..=CAP).contains(&s.budget(CAP)),
            "burst {i}: {}",
            s.budget(CAP)
        );
    }
    // three requests per burst with a longer gap before the last (the UI message)
    let mut s = AdaptiveSpin::with_bursts(true);
    let mut caught = 0;
    for _ in 0..100 {
        s.arrived(5_000_000);
        for gap in [3_000u64, 22_000] {
            if s.budget(CAP) > gap {
                s.arrived(gap);
                s.caught(gap);
                caught += 1;
            } else {
                s.missed(CAP);
                s.arrived(gap);
            }
        }
        s.missed(CAP);
    }
    assert!(caught >= 195, "{caught}");
    assert!(s.budget(CAP) >= 44_000);
}

#[test]
fn steady_idle_still_decays_to_the_floor() {
    let mut s = AdaptiveSpin::with_bursts(true);
    for _ in 0..50 {
        burst(&mut s, 20_000, 2);
    }
    assert!(s.budget(CAP) >= 40_000);
    // lone requests, seconds apart: the budget halves as today, the learnt gap goes with it
    let mut steps = 0;
    while s.budget(CAP) > AdaptiveSpin::FLOOR_NS {
        s.arrived(2_000_000_000);
        s.missed(CAP);
        steps += 1;
        // (from caught's ceiling of 1 ms to the floor is eight halvings, as today)
        assert!(steps <= 8, "decays as fast as today");
    }
    for _ in 0..40 {
        s.arrived(2_000_000_000);
        s.missed(CAP);
    }
    assert_eq!(s.budget(CAP), AdaptiveSpin::FLOOR_NS);
    // a request just outside the burst window is a lone one
    s.arrived(AdaptiveSpin::BURST_NS);
    s.missed(CAP);
    assert_eq!(s.budget(CAP), AdaptiveSpin::FLOOR_NS);
    // the gap is gone too: one burst end without a new sample does not bring the budget back
    s.missed(CAP);
    assert_eq!(s.budget(CAP), AdaptiveSpin::FLOOR_NS);
}

/// A steady stream whose gaps lie between half the cap and the burst window: no spin can catch
/// a request (the cap is under the gap), so the budget must halve to the floor as today rather
/// than spin the whole cap before every request.
#[test]
fn a_stream_the_cap_cannot_catch_decays_as_today() {
    for gap in [26_000u64, 60_000, 99_000] {
        let mut s = AdaptiveSpin::with_bursts(true);
        let mut spun = 0u64;
        for _ in 0..200 {
            let b = s.budget(CAP);
            if b > gap {
                s.arrived(gap);
                s.caught(gap);
            } else {
                spun += b;
                s.missed(CAP);
                s.arrived(gap);
            }
        }
        assert_eq!(s.budget(CAP), AdaptiveSpin::FLOOR_NS, "gap {gap}");
        // about the floor per request, not the cap
        assert!(
            spun < 200 * 2 * AdaptiveSpin::FLOOR_NS + 200_000,
            "gap {gap}: {spun}"
        );
    }
    // a burst whose gap fits under half the cap still keeps its budget
    let mut s = AdaptiveSpin::with_bursts(true);
    burst(&mut s, 24_000, 1);
    assert_eq!(s.budget(CAP), 48_000);
}

#[test]
fn the_cap_and_overload_still_win() {
    let mut s = AdaptiveSpin::with_bursts(true);
    for _ in 0..50 {
        burst(&mut s, 90_000, 3);
        // never past the cap (VMMATE_SRV_SPIN_US), whatever the gap
        assert!(s.budget(CAP) <= CAP);
        // an overloaded machine never spins (the cap is 0 then)
        assert_eq!(s.budget(0), 0);
        assert!(s.budget(7_000) <= 7_000);
    }
    // a kept budget (twice a 20 us gap) still gives way to a smaller cap and to overload
    let mut s = AdaptiveSpin::with_bursts(true);
    for _ in 0..20 {
        burst(&mut s, 20_000, 2);
        assert!((40_000..=CAP).contains(&s.budget(CAP)), "{}", s.budget(CAP));
        assert_eq!(s.budget(7_000), 7_000);
        assert_eq!(s.budget(0), 0);
    }
    // absurd samples neither overflow nor pass caught's ceiling
    s.arrived(u64::MAX);
    s.arrived(AdaptiveSpin::BURST_NS - 1);
    s.caught(u64::MAX);
    s.missed(CAP);
    assert!(s.budget(u64::MAX) <= 1_000_000);
}

#[test]
fn the_spin_is_todays_while_the_switch_is_off() {
    // the same events, with and without the arrivals reported: identical budgets throughout
    let (mut a, mut b) = (AdaptiveSpin::new(), AdaptiveSpin::with_bursts(false));
    let mut rng = Rng(42);
    for _ in 0..5000 {
        let gap = rng.below(200_000) as u64;
        b.arrived(gap);
        if rng.below(3) == 0 {
            a.caught(gap);
            b.caught(gap);
        } else {
            a.missed(CAP);
            b.missed(CAP);
        }
        assert_eq!(a.budget(u64::MAX), b.budget(u64::MAX));
    }
    // the switch: the registry piece of VMMATE_INSTALL_FAST, in the server's own environment
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |n: &str| {
            pairs
                .iter()
                .find(|p| p.0 == n)
                .map(|p| std::ffi::OsString::from(p.1))
        }
    };
    assert!(!burst_spin_on(&env(&[])));
    assert!(!burst_spin_on(&env(&[("VMMATE_INSTALL_FAST", "0")])));
    assert!(!burst_spin_on(&env(&[("VMMATE_INSTALL_FAST", "off")])));
    assert!(!burst_spin_on(&env(&[("VMMATE_INSTALL_FAST", "files")])));
    assert!(!burst_spin_on(&env(&[("VMMATE_TOKEN_FAST", "1")])));
    // neither `1` nor `reg` turns S on (the_burst_spin_costs_more_than_it_saves_...)
    assert!(!burst_spin_on(&env(&[("VMMATE_INSTALL_FAST", "1")])));
    assert!(!burst_spin_on(&env(&[(
        "VMMATE_INSTALL_FAST",
        "basic,reg"
    )])));
    assert!(!burst_spin_on(&env(&[(
        "VMMATE_INSTALL_FAST",
        "files,reg"
    )])));
    assert!(burst_spin_on(&env(&[(
        "VMMATE_INSTALL_FAST",
        "files,reg,spin"
    )])));
    assert!(burst_spin_on(&env(&[("VMMATE_INSTALL_FAST", " Spin ")])));
}

/// mod.rs `run` replayed over a cadence of request gaps (ns from a reply to the next request):
/// a gap under the budget is caught (spun for the gap), else the spin runs out (spun for the
/// whole budget) and the request wakes the server, found `WAKE` later. Returns the ns spun and
/// the wake-ups.
fn replay(a: &mut AdaptiveSpin, gaps: impl Iterator<Item = u64>) -> (u64, u64) {
    const WAKE: u64 = 10_000;
    let (mut spun, mut wakes) = (0, 0);
    for d in gaps {
        let b = a.budget(CAP);
        if d < b {
            spun += d;
            a.arrived(d);
            a.caught(d);
        } else {
            spun += b;
            wakes += 1;
            a.missed(CAP);
            a.arrived(d + WAKE);
        }
    }
    (spun, wakes)
}

/// The cause of the `reg` arm's loss on msi-inkscape (M2, 14 Nov, n=5: vmmate-server CPU
/// 2.01 -> 2.79 s, app 9.56 -> 11.03 s, the same requests): at an install's cadence S trades a
/// server spin longer than a futex wake-up pair (2-20 us) for each wake-up it saves, on a
/// user-interactive thread that takes a performance core from the installer. Short gaps are
/// caught without S; S only changes the 15-25 us gaps, and there every saved wake-up costs more
/// than 20 us of spinning. So S is no longer part of `reg`.
#[test]
fn the_burst_spin_costs_more_than_it_saves_at_an_install_s_cadence() {
    // (requests per burst, gap inside, gap between), with a +-25 % jitter
    for (k, inside, between) in [(2u64, 15_000u64, 60_000u64), (6, 20_000, 150_000)] {
        let gaps = || {
            let mut x = 0x9e37_79b9_7f4a_7c15u64;
            (0..20_000 * k).map(move |i| {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let base = if i % k == k - 1 { between } else { inside };
                base * 3 / 4 + (x >> 33) % (base / 2)
            })
        };
        let (off_spun, off_wakes) = replay(&mut AdaptiveSpin::new(), gaps());
        let (s_spun, s_wakes) = replay(&mut AdaptiveSpin::with_bursts(true), gaps());
        assert!(
            s_wakes < off_wakes,
            "S saves wake-ups ({k}, {inside}): {s_wakes} {off_wakes}"
        );
        let per_wake = (s_spun - off_spun) / (off_wakes - s_wakes);
        assert!(
            per_wake > 20_000,
            "({k}, {inside}, {between}) S spins {per_wake} ns per saved wake-up"
        );
    }
    // and with gaps the plain rule catches, S changes nothing
    let short = || (0..40_000u64).map(|i| if i % 4 == 3 { 150_000 } else { 5_000 });
    assert_eq!(
        replay(&mut AdaptiveSpin::new(), short()),
        replay(&mut AdaptiveSpin::with_bursts(true), short())
    );
}
