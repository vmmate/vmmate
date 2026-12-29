// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! TOK1: kept process-token handles against the in-memory mirror model of obj/tests.rs (the
//! server's table for one process, the writer's token words). One test per row of the
//! invalidation table in docs/designs/tok1-token-open.md §4.

use super::super::layout::*;
use super::super::tests::{Env, Proc, client, env_with};
use super::super::words::W_TOKEN_EPOCH;
use super::super::writer;
use super::super::{TEST_LOCK, index_of, token};
use super::*;

const TOKEN_QUERY: u32 = 8;
const PROC_TOKEN: u64 = 0x7000;
const OBJ_INHERIT: u32 = 2;
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const GENERIC_READ: u32 = 0x8000_0000;
const TOKEN_READ: u32 = 0x2_0008;
const SID_USER: [u8; 28] = [
    1, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xe8, 3, 0, 0,
];

/// Restores the writer's impersonation count when a test ends (format refuses token counters
/// while it is not 0).
struct Imp(i32);
impl Imp {
    fn add(&mut self, d: i32) {
        writer::vmm_ht_token_changed(d, 0);
        self.0 += d;
    }
}
impl Drop for Imp {
    fn drop(&mut self) {
        if self.0 != 0 {
            writer::vmm_ht_token_changed(-self.0, 0);
        }
    }
}

struct World {
    e: Env,
    p: Proc,
    /// the mirror flags of the server's new handles (F_DEFER: K2 may queue their close)
    flags: u8,
    _g: std::sync::MutexGuard<'static, ()>,
}

fn world(sw: u32) -> World {
    let g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env_with(FEAT_PUSH_FD | FEAT_CLOSE_QUEUE | FEAT_TOKEN_EPOCH | FEAT_TOKEN_SD);
    let p = Proc::new(0x60);
    client(&e, &p);
    set_switches_for_tests(sw);
    token::set_switches_for_tests(token::F_ON);
    token::reset_for_tests();
    reset_for_tests();
    World {
        e,
        p,
        flags: 0,
        _g: g,
    }
}

impl World {
    /// NtOpenProcessTokenEx as the glue runs it: the local answer or the server's (stale kept
    /// handles close in NtClose, never here: this open may run under fd_cache_mutex).
    /// Returns (handle, answered here).
    fn open(&mut self, process: u32, access: u32, attributes: u32) -> (u32, bool) {
        let mut h = 0u32;
        let mut t = OpenTicket::default();
        // SAFETY: h and t are live locals.
        if unsafe { vmm_tokopen_open(process, access, attributes, &mut h, &mut t) } == 1 {
            return (h, true);
        }
        // MAXIMUM_ALLOWED: the process's owner gets everything (TOKEN_ALL_ACCESS); GENERIC_READ
        // maps to TOKEN_READ (STANDARD_RIGHTS_READ | TOKEN_QUERY)
        let granted = if access & MAXIMUM_ALLOWED != 0 {
            0xf_01ff
        } else if access == GENERIC_READ {
            TOKEN_READ
        } else {
            access
        };
        self.apply_queue();
        let h = self.p.alloc(PROC_TOKEN, granted, ty::TOKEN, self.flags);
        // SAFETY: t came from vmm_tokopen_open.
        unsafe { vmm_tokopen_opened(&t, 0, h) };
        (h, false)
    }

    /// NtClose's drain: stale kept handles go into the close queue by generation;
    /// the glue's loop never gets a handle to send to NtClose.
    fn drain(&mut self) {
        assert_eq!(vmm_tokopen_stale(), 0, "no close without a generation");
    }

    /// What the server does before every request and on the doorbell: applies the close queue
    /// through close_handle with no current thread, whose get_handle lets a queued close of a
    /// hidden handle through only when its slot is marked closing.
    fn apply_queue(&mut self) -> usize {
        let mut n = 0;
        if writer::drain_begin() {
            while let Some((r, i)) = writer::take() {
                assert_eq!(r, self.p.region);
                let h = ((i + 1) << 2) as u32;
                assert!(
                    !self.hidden_at_server(h, 1),
                    "a queued close of a kept handle that is not marked closing"
                );
                assert_eq!(self.p.close(h), 0, "a queued close fails");
                n += 1;
            }
        }
        n
    }

    /// NtClose as the glue runs it: stale kept handles drained first, then 1 kept / 2 invalid
    /// answered here, else the server closes.
    fn nt_close(&mut self, h: u32) -> u32 {
        self.drain();
        match vmm_tokopen_close(h) {
            1 => 0,
            2 => STATUS_INVALID_HANDLE,
            _ => self.server_close(h),
        }
    }

    /// The server's close_handle with the glue: its get_handle refuses a hidden handle, except
    /// a close from the owning process of one marked closing (writer::vmm_ht_hidden).
    fn server_close(&mut self, h: u32) -> u32 {
        self.apply_queue();
        if self.hidden_at_server(h, 1) {
            return STATUS_INVALID_HANDLE;
        }
        self.p.close(h)
    }

    /// Whether the server's get_handle refuses `h` (`closing_ok` 1: in a close from its process).
    fn hidden_at_server(&self, h: u32, closing_ok: i32) -> bool {
        let i = index_of(h).unwrap() as u32;
        writer::vmm_ht_hidden(self.p.region as i32, i, closing_ok) == 1
    }

    fn bump_epoch(&self) {
        writer::vmm_ht_token_changed(0, 0);
    }

    fn epoch(&self) -> u64 {
        self.e.w.a64(W_TOKEN_EPOCH).unwrap().load(Ordering::Relaxed)
    }
}

const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;

/// The msi loop: open, close, open gets the kept handle back with no request.
fn kept_handle(w: &mut World) -> u32 {
    let (h, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local, "the first open asks the server");
    assert_eq!(w.nt_close(h), 0);
    h
}

#[test]
fn switch_is_default_on_and_follows_the_routing_switches() {
    let cfg = |vars: &'static [(&'static str, &'static str)]| {
        crate::config::Config::from_env(&|k: &str| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.as_bytes())
        })
    };
    assert_eq!(decide(&cfg(&[])), F_ON);
    assert_eq!(token::decide(&cfg(&[])), token::F_ON | token::F_USER);
    assert_eq!(
        decide(&cfg(&[
            ("VMMATE_NT_ON", "token_info"),
            ("VMMATE_TOKEN_FAST", "0")
        ])),
        0,
        "K7b alone keeps no handles"
    );
    assert_eq!(decide(&cfg(&[("VMMATE_TOKEN_FAST", "1")])), F_ON);
    assert_eq!(decide(&cfg(&[("VMMATE_TOKEN_FAST", "0")])), 0);
    assert_eq!(
        decide(&cfg(&[
            ("VMMATE_TOKEN_FAST", "1"),
            ("VMMATE_NT_OFF", "NtOpenProcessTokenEx")
        ])),
        0
    );
    assert_eq!(
        decide(&cfg(&[("VMMATE_TOKEN_FAST", "1"), ("VMMATE_NT_OBJ", "0")])),
        0
    );
    assert_eq!(
        decide(&cfg(&[("VMMATE_TOKEN_FAST", "1"), ("VMMATE_NT", "0")])),
        0
    );
    assert_eq!(
        decide(&cfg(&[
            ("VMMATE_TOKEN_FAST", "1"),
            ("VMMATE_NT_VERIFY", "NtOpenProcessTokenEx")
        ])),
        F_ON | F_VERIFY
    );
    assert_eq!(
        decide(&cfg(&[
            ("VMMATE_TOKEN_FAST", "1"),
            ("VMMATE_NT_VERIFY", "OBJ")
        ])),
        F_ON | F_VERIFY
    );
    // the switch turns K7b's query cache on too, and its own kill switch still works
    assert_eq!(
        token::decide(&cfg(&[("VMMATE_TOKEN_FAST", "1")])),
        token::F_ON | token::F_USER,
        "TOK1's switch answers TokenUser only"
    );
    assert_eq!(
        token::decide(&cfg(&[
            ("VMMATE_TOKEN_FAST", "1"),
            ("VMMATE_NT_ON", "token_info")
        ])),
        token::F_ON
    );
    assert_eq!(
        token::decide(&cfg(&[
            ("VMMATE_TOKEN_FAST", "1"),
            ("VMMATE_NT_OFF", "token_info")
        ])),
        0
    );
    assert_eq!(token::decide(&cfg(&[("VMMATE_TOKEN_FAST", "0")])), 0);
    // VMMATE_TOKEN_FAST=verify: on, compared with the server (VMMATE_NT_VERIFY does not pass the
    // controller)
    assert_eq!(
        decide(&cfg(&[("VMMATE_TOKEN_FAST", "verify")])),
        F_ON | F_VERIFY
    );
    assert_eq!(
        token::decide(&cfg(&[("VMMATE_TOKEN_FAST", "verify")])),
        token::F_ON | token::F_USER | token::F_VERIFY
    );
}

#[test]
fn switched_off_nothing_is_recorded_or_kept() {
    let mut w = world(0);
    let (h, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(vmm_tokopen_close(h), 0);
    assert_eq!(w.p.close(h), 0);
    let (_, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(counter(ctr::LEARNT), 0);
}

#[test]
fn open_close_open_reuses_the_handle() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    assert_eq!(counter(ctr::LEARNT), 1);
    assert_eq!(counter(ctr::KEPT), 1);
    for _ in 0..100 {
        let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
        assert!(local);
        assert_eq!(h2, h, "the kept handle, as Windows' LIFO reuse");
        assert_eq!(w.nt_close(h2), 0);
    }
    assert_eq!(counter(ctr::LOCAL), 100);
    assert_eq!(counter(ctr::SERVER), 1);
    assert!(w.p.closed.is_empty(), "the server closed nothing");
}

#[test]
fn second_close_is_invalid() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    assert_eq!(w.nt_close(h), STATUS_INVALID_HANDLE);
    assert_eq!(w.nt_close(h), STATUS_INVALID_HANDLE);
    assert_eq!(counter(ctr::INVALID), 2);
    // reopened, it is the program's again
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(local && h2 == h);
    assert_eq!(w.nt_close(h2), 0);
}

#[test]
fn query_on_kept_handle_is_invalid() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    let mut buf = [0u8; 64];
    let mut ret = 0u32;
    let mut t = token::Ticket::default();
    // SAFETY: the buffer, ret and t are live locals of the given sizes.
    let r = unsafe {
        token::vmm_tok_query(
            h,
            token::class::USER,
            buf.as_mut_ptr(),
            64,
            &mut ret,
            &mut t,
        )
    };
    assert_eq!((r, t.status), (1, STATUS_INVALID_HANDLE));
    let (h2, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    // SAFETY: as above.
    let r = unsafe {
        token::vmm_tok_query(
            h2,
            token::class::USER,
            buf.as_mut_ptr(),
            64,
            &mut ret,
            &mut t,
        )
    };
    assert_eq!(
        r, 0,
        "an issued handle asks the server (nothing learnt yet)"
    );
}

/// The server's TokenUser reply at the caller's buffer, then learnt by K7b.
fn learn_user(h: u32) -> [u8; 64] {
    let mut buf = [0u8; 64];
    let mut ret = 0u32;
    let mut t = token::Ticket::default();
    // SAFETY: live locals.
    let r = unsafe {
        token::vmm_tok_query(
            h,
            token::class::USER,
            buf.as_mut_ptr(),
            64,
            &mut ret,
            &mut t,
        )
    };
    assert_eq!(r, 0);
    let base = buf.as_ptr() as u64;
    buf[..8].copy_from_slice(&(base + 16).to_le_bytes());
    buf[16..44].copy_from_slice(&SID_USER);
    // SAFETY: t came from vmm_tok_query; buf holds 64 bytes.
    unsafe {
        token::vmm_tok_done(
            &t,
            token::class::USER,
            0,
            buf.as_ptr(),
            64,
            44,
            1,
            core::ptr::null(),
        )
    };
    buf
}

fn query_local(h: u32) -> bool {
    let mut buf = [0u8; 64];
    let mut ret = 0u32;
    let mut t = token::Ticket::default();
    // SAFETY: live locals.
    let r = unsafe {
        token::vmm_tok_query(
            h,
            token::class::USER,
            buf.as_mut_ptr(),
            64,
            &mut ret,
            &mut t,
        )
    };
    if r == 1 {
        assert_eq!(t.status, 0);
        assert_eq!(&buf[16..44], &SID_USER);
        assert_eq!(ret, 44);
    }
    r == 1
}

#[test]
fn the_whole_get_user_sid_loop_makes_no_request() {
    let mut w = world(F_ON);
    let (h, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    learn_user(h);
    assert_eq!(w.nt_close(h), 0);
    let local0 = token::counter(token::ctr::LOCAL);
    for _ in 0..50 {
        let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
        assert!(local);
        assert!(
            query_local(h2),
            "K7b answers TokenUser on the reused handle"
        );
        assert_eq!(w.nt_close(h2), 0);
    }
    assert_eq!(counter(ctr::SERVER), 1);
    assert_eq!(token::counter(token::ctr::LOCAL) - local0, 50);
}

#[test]
fn epoch_move_drains_and_refuses() {
    // the primary token replaced (set_process_info) and every other change patch 0025 counts
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    let e0 = w.epoch();
    w.bump_epoch();
    assert_ne!(w.epoch(), e0);
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local, "the server decides after any token change");
    assert!(w.p.closed.is_empty(), "the open closes nothing");
    assert_eq!(counter(ctr::DRAINED), 0);
    // an issued handle granted before a change is not kept at its close, and the close drains
    // the stale kept handle first
    w.bump_epoch();
    assert_eq!(w.nt_close(h2), 0);
    assert_eq!(
        w.p.closed,
        vec![index_of(h).unwrap(), index_of(h2).unwrap()],
        "the stale kept handle was closed in the server, then the program's"
    );
    assert_eq!(counter(ctr::DRAINED), 1);
    assert_eq!(counter(ctr::KEPT), 1, "only the first close kept a handle");
    assert_eq!(KEPT.load(Ordering::Relaxed), 0);
}

#[test]
fn sd_change_bumps_epoch() {
    // server/token.c token_set_sd calls vmm_ht_token_changed(0, 0) (TOK1 glue): the access check
    // of the next open may answer differently, so nothing kept is handed out
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    let e0 = w.epoch();
    writer::vmm_ht_token_changed(0, 0);
    assert_eq!(w.epoch(), e0 + 1);
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_ne!(h2, 0);
    assert_eq!(w.nt_close(h2), 0);
    assert_eq!(
        w.apply_queue(),
        1,
        "the next close queued the stale kept handle"
    );
    assert!(
        w.p.closed.contains(&index_of(h).unwrap()),
        "the server's next pass closed it"
    );
}

#[test]
fn privilege_adjust_invalidates_open_and_query() {
    let mut w = world(F_ON);
    let (h, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    learn_user(h);
    assert!(query_local(h));
    // AdjustTokenPrivileges through another handle (adjust_token_privileges bumps the epoch)
    let adj = w.p.alloc(PROC_TOKEN, TOKEN_QUERY | 0x20, ty::TOKEN, 0);
    w.bump_epoch();
    assert!(!query_local(h), "K7b relearns after the change");
    assert_eq!(w.nt_close(h), 0);
    assert!(
        w.p.closed.contains(&index_of(h).unwrap()),
        "granted before the change: not kept"
    );
    let (_, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(w.nt_close(adj), 0);
}

#[test]
fn impersonating_thread_blocks_hand_out() {
    let mut w = world(F_ON);
    let mut imp = Imp(0);
    let h = kept_handle(&mut w);
    imp.add(1); // some thread (any process) starts impersonating: the epoch moves too
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(counter(ctr::IMP), 1);
    assert_eq!(w.nt_close(h2), 0);
    let (_, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local, "nothing is recorded while a thread impersonates");
    imp.add(-1); // it stops: the epoch moved again, so the server still decides once
    let (h3, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(w.nt_close(h3), 0);
    let (h4, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(local && h4 == h3);
    let _ = h;
}

#[test]
fn two_impersonating_threads() {
    let mut w = world(F_ON);
    let mut imp = Imp(0);
    let h = kept_handle(&mut w);
    learn_user(PSEUDO_SELF_TOKEN);
    imp.add(1);
    imp.add(1);
    // neither thread's open is answered here, and the effective-token pseudo handle (-6) of
    // either thread asks the server (K7b): each may hold a different impersonation token
    for _ in 0..2 {
        let (_, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
        assert!(!local);
    }
    let mut buf = [0u8; 64];
    let mut ret = 0u32;
    let mut t = token::Ticket::default();
    // SAFETY: live locals.
    let r = unsafe {
        token::vmm_tok_query(
            PSEUDO_EFFECTIVE,
            token::class::USER,
            buf.as_mut_ptr(),
            64,
            &mut ret,
            &mut t,
        )
    };
    assert_eq!(
        (r, t.flags),
        (0, 0),
        "-6 asks the server and learns nothing"
    );
    let _ = h;
}

/// -4: the process token's pseudo handle (learnt as K7b's process key).
const PSEUDO_SELF_TOKEN: u32 = 0xffff_fffc;
const PSEUDO_EFFECTIVE: u32 = 0xffff_fffa;

#[test]
fn duplicate_handle_is_not_kept() {
    let mut w = world(F_ON);
    let (h, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    // DuplicateHandle(h) and NtDuplicateToken: handles this module did not open
    let dup = w.p.alloc(PROC_TOKEN, TOKEN_QUERY, ty::TOKEN, 0);
    let copy = w.p.alloc(0x7100, TOKEN_QUERY | 2, ty::TOKEN, 0);
    assert_eq!(vmm_tokopen_close(dup), 0);
    assert_eq!(vmm_tokopen_close(copy), 0);
    assert_eq!(w.p.close(dup), 0);
    assert_eq!(w.p.close(copy), 0);
    assert_eq!(w.nt_close(h), 0);
    assert_eq!(counter(ctr::KEPT), 1, "only the recorded open is kept");
}

#[test]
fn reused_index_is_forgotten() {
    let mut w = world(F_ON);
    let (h, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    // another process closes it (DuplicateHandle with DUPLICATE_CLOSE_SOURCE); the index is
    // reallocated for an event with a new generation
    assert_eq!(w.p.close(h), 0);
    let ev = w.p.alloc(0x9000, 0x1f0003, ty::EVENT, 0);
    assert_eq!(ev, h, "same value, another object");
    assert_eq!(w.nt_close(ev), 0, "the event closes in the server");
    assert_eq!(counter(ctr::FORGOT), 1);
    assert_eq!(counter(ctr::KEPT), 0);
    // a reused value that is a token again (another open, through the server) is not kept by
    // the old record either: its generation differs
    let (h2, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert_eq!(h2, h);
    assert_eq!(w.nt_close(h2), 0);
    assert_eq!(counter(ctr::KEPT), 1, "kept by its own record");
}

#[test]
fn changed_behind_our_back_is_forgotten() {
    let mut w = world(F_ON);
    // a kept handle whose flags were set behind us (another process's DuplicateHandle in place,
    // a use-after-close SetHandleInformation)
    let h = kept_handle(&mut w);
    w.p.change(h, TOKEN_QUERY | ACCESS_INHERIT, 0);
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local, "an inheritable handle is never handed out");
    assert_ne!(h2, h);
    assert_eq!(counter(ctr::FORGOT), 1);
    assert_eq!(
        vmm_tokopen_close(h),
        0,
        "forgotten: its close is the server's"
    );
    // a kept handle closed behind us and its value reused
    assert_eq!(w.nt_close(h2), 0);
    assert_eq!(w.p.close(h2), 0);
    let ev = w.p.alloc(0x9000, 0x1f0003, ty::EVENT, 0);
    assert_eq!(ev, h2);
    let (h3, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local, "the value names an event now");
    assert_ne!(h3, ev);
    assert_eq!(w.nt_close(ev), 0);
    assert!(w.p.closed.contains(&index_of(ev).unwrap()));
    // the stale record is never closed through the server by the drain either
    w.bump_epoch();
    assert_eq!(vmm_tokopen_stale(), 0);
}

#[test]
fn inheritable_or_protected_is_not_kept() {
    let mut w = world(F_ON);
    // SetHandleInformation(HANDLE_FLAG_INHERIT) then CloseHandle: the server closes it
    let (h, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    w.p.change(h, TOKEN_QUERY | ACCESS_INHERIT, 0);
    assert_eq!(w.nt_close(h), 0);
    assert!(w.p.closed.contains(&index_of(h).unwrap()));
    // HANDLE_FLAG_PROTECT_FROM_CLOSE: the server refuses the close, nothing is kept
    let (h2, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    w.p.change(h2, TOKEN_QUERY | ACCESS_PROTECT, 0);
    assert_eq!(w.nt_close(h2), 0xc000_0235);
    assert_eq!(counter(ctr::KEPT), 0);
    // an answer that already carries a reserved bit is never recorded
    let mut t = OpenTicket::default();
    let mut out = 0;
    // SAFETY: live locals.
    unsafe { vmm_tokopen_open(PSEUDO_SELF, TOKEN_QUERY, 0, &mut out, &mut t) };
    let h3 =
        w.p.alloc(PROC_TOKEN, TOKEN_QUERY | ACCESS_INHERIT, ty::TOKEN, 0);
    // SAFETY: t came from vmm_tokopen_open.
    unsafe { vmm_tokopen_opened(&t, 0, h3) };
    assert_eq!(vmm_tokopen_close(h3), 0);
}

#[test]
fn only_the_plain_self_open_is_served() {
    let mut w = world(F_ON);
    let mut t = OpenTicket::default();
    let mut out = 0u32;
    // SAFETY: live locals.
    let r = unsafe { vmm_tokopen_open(PSEUDO_SELF, TOKEN_QUERY, OBJ_INHERIT, &mut out, &mut t) };
    assert_eq!(r, 0);
    assert_eq!(t.flags, 0, "OBJ_INHERIT: not recorded");
    // SAFETY: live locals.
    let r = unsafe { vmm_tokopen_open(0x44, TOKEN_QUERY, 0, &mut out, &mut t) };
    assert_eq!(r, 0);
    assert_eq!(t.flags, 0, "a real process handle: not recorded");
    let h = kept_handle(&mut w);
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY | 0x20, 0);
    assert!(!local, "another access is another request");
    let (h3, local) = w.open(PSEUDO_SELF, MAXIMUM_ALLOWED, 0);
    assert!(!local);
    assert!(h2 != h && h3 != h);
    let (h4, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(local && h4 == h);
    // a failed open records nothing
    // SAFETY: live locals.
    unsafe { vmm_tokopen_open(PSEUDO_SELF, 0x10, 0, &mut out, &mut t) };
    // SAFETY: t came from vmm_tokopen_open.
    unsafe { vmm_tokopen_opened(&t, 0xc000_0022, 0) };
    assert_eq!(
        counter(ctr::LEARNT),
        1,
        "write-capable and failed opens are not recorded"
    );
    // a write-capable handle (TOKEN_ADJUST_PRIVILEGES, MAXIMUM_ALLOWED) is never kept
    assert_eq!(w.nt_close(h2), 0);
    assert_eq!(w.nt_close(h3), 0);
    assert!(
        w.p.closed.contains(&index_of(h2).unwrap()) && w.p.closed.contains(&index_of(h3).unwrap())
    );
}

#[test]
fn stash_is_bounded() {
    let mut w = world(F_ON);
    let hs: Vec<u32> = (0..SLOTS + 2)
        .map(|_| w.open(PSEUDO_SELF, TOKEN_QUERY, 0).0)
        .collect();
    assert_eq!(
        counter(ctr::LEARNT),
        SLOTS as u64,
        "the table holds SLOTS records"
    );
    for &h in &hs {
        assert_eq!(w.nt_close(h), 0);
    }
    assert_eq!(counter(ctr::KEPT), KEEP_MAX as u64);
    assert_eq!(KEPT.load(Ordering::Relaxed) as usize, KEEP_MAX);
    assert_eq!(w.p.closed.len(), hs.len() - KEEP_MAX);
    for _ in 0..KEEP_MAX {
        assert!(w.open(PSEUDO_SELF, TOKEN_QUERY, 0).1);
    }
    assert!(!w.open(PSEUDO_SELF, TOKEN_QUERY, 0).1);
}

#[test]
fn busy_lock_falls_back() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    TABLE.lock.store(true, Ordering::Release);
    let mut t = OpenTicket::default();
    let mut out = 0u32;
    // SAFETY: live locals.
    let r = unsafe { vmm_tokopen_open(PSEUDO_SELF, TOKEN_QUERY, 0, &mut out, &mut t) };
    assert_eq!(r, 0);
    assert_eq!(vmm_tokopen_close(h), 0);
    assert!(!kept(h));
    assert_eq!(vmm_tokopen_stale(), 0);
    TABLE.lock.store(false, Ordering::Release);
    assert!(kept(h));
}

#[test]
fn verify_mode_compares_with_the_server() {
    let mut w = world(F_ON | F_VERIFY);
    let h = kept_handle(&mut w);
    // every open goes to the server; the kept handle's object and access are compared
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_ne!(h2, h);
    assert_eq!((counter(ctr::VERIFIED), counter(ctr::VDIFF)), (1, 0));
    // a server answering another object is a vdiff
    let mut t = OpenTicket::default();
    let mut out = 0u32;
    // SAFETY: live locals.
    unsafe { vmm_tokopen_open(PSEUDO_SELF, TOKEN_QUERY, 0, &mut out, &mut t) };
    assert_eq!(t.flags & T_PREDICTED, T_PREDICTED);
    let other = w.p.alloc(0x7100, TOKEN_QUERY, ty::TOKEN, 0);
    // SAFETY: t came from vmm_tokopen_open.
    unsafe { vmm_tokopen_opened(&t, 0, other) };
    assert_eq!((counter(ctr::VERIFIED), counter(ctr::VDIFF)), (2, 1));
    assert_eq!(counter(ctr::LOCAL), 0);
}

#[test]
fn threads_racing_open_and_close_never_share_a_handle() {
    // Two threads run the msi loop; the server model is behind a mutex. A handle is in `held`
    // from the moment an open returns it until its close has run (the set's lock spans the close,
    // so a legitimate hand-out after the close cannot collide), and a thread holds it for a while:
    // a handle handed to both threads at once fails the insert.
    let mut w = world(F_ON);
    let (a, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    let (b, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert_eq!((w.nt_close(a), w.nt_close(b)), (0, 0));
    let p = std::sync::Mutex::new(&mut w.p);
    let held = std::sync::Mutex::new(std::collections::HashSet::new());
    std::thread::scope(|sc| {
        for _ in 0..2 {
            sc.spawn(|| {
                for _ in 0..2000 {
                    let mut out = 0u32;
                    let mut t = OpenTicket::default();
                    // SAFETY: live locals.
                    let local =
                        unsafe { vmm_tokopen_open(PSEUDO_SELF, TOKEN_QUERY, 0, &mut out, &mut t) };
                    let h = if local == 1 {
                        out
                    } else {
                        let mut g = p.lock().unwrap();
                        let h = g.alloc(PROC_TOKEN, TOKEN_QUERY, ty::TOKEN, 0);
                        // SAFETY: t came from vmm_tokopen_open.
                        unsafe { vmm_tokopen_opened(&t, 0, h) };
                        h
                    };
                    assert!(
                        held.lock().unwrap().insert(h),
                        "handle {h:#x} handed out twice"
                    );
                    for _ in 0..16 {
                        std::thread::yield_now();
                    }
                    let mut g = held.lock().unwrap();
                    if vmm_tokopen_close(h) == 0 {
                        assert_eq!(p.lock().unwrap().close(h), 0);
                    }
                    g.remove(&h);
                }
            });
        }
    });
    assert!(counter(ctr::LOCAL) > 0);
}

/// The server's answer is recorded only when the epoch it was granted under is still current:
/// a change between the open's read of the counters and its record step (another thread's
/// privilege adjust, SD write, primary-token swap) makes the handle a plain one.
#[test]
fn epoch_move_between_open_and_record_is_not_recorded() {
    let mut w = world(F_ON);
    let mut h = 0u32;
    let mut t = OpenTicket::default();
    // SAFETY: live locals.
    let r = unsafe { vmm_tokopen_open(PSEUDO_SELF, TOKEN_QUERY, 0, &mut h, &mut t) };
    assert_eq!(r, 0);
    let e0 = w.epoch();
    w.bump_epoch(); // the server changed the token after granting, before the reply was read
    assert_ne!(w.epoch(), e0);
    let h = w.p.alloc(PROC_TOKEN, TOKEN_QUERY, ty::TOKEN, 0);
    // SAFETY: t came from vmm_tokopen_open.
    unsafe { vmm_tokopen_opened(&t, 0, h) };
    assert_eq!(
        counter(ctr::LEARNT),
        0,
        "granted under an old epoch: not recorded"
    );
    assert_eq!(vmm_tokopen_close(h), 0, "the close goes to the server");
    assert_eq!(w.p.close(h), 0);
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(w.nt_close(h2), 0);
    let (h3, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(
        local && h3 == h2,
        "the next quiet open is recorded and kept"
    );
}

/// A thread that starts impersonating between the open and its record step blocks the record
/// (the count is not 0); one that starts and stops in that window still moved the epoch twice.
#[test]
fn impersonation_move_between_open_and_record_is_not_recorded() {
    let mut w = world(F_ON);
    let mut imp = Imp(0);
    for stops_too in [false, true] {
        let mut out = 0u32;
        let mut t = OpenTicket::default();
        // SAFETY: live locals.
        let r = unsafe { vmm_tokopen_open(PSEUDO_SELF, TOKEN_QUERY, 0, &mut out, &mut t) };
        assert_eq!(r, 0);
        imp.add(1);
        if stops_too {
            imp.add(-1);
        }
        let h = w.p.alloc(PROC_TOKEN, TOKEN_QUERY, ty::TOKEN, 0);
        // SAFETY: t came from vmm_tokopen_open.
        unsafe { vmm_tokopen_opened(&t, 0, h) };
        assert_eq!(counter(ctr::LEARNT), 0, "stops too: {stops_too}");
        assert_eq!(vmm_tokopen_close(h), 0);
        assert_eq!(w.p.close(h), 0);
        if !stops_too {
            imp.add(-1);
        }
    }
    let (h, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(w.nt_close(h), 0);
    assert!(w.open(PSEUDO_SELF, TOKEN_QUERY, 0).1);
}

/// GENERIC_READ is granted as TOKEN_READ, which is read-only, so it is kept; the requested mask
/// is the key, so a TOKEN_QUERY open never gets the GENERIC_READ handle or the reverse.
#[test]
fn generic_read_is_kept_under_its_own_key() {
    let mut w = world(F_ON);
    let (g, local) = w.open(PSEUDO_SELF, GENERIC_READ, 0);
    assert!(!local);
    assert_eq!(w.nt_close(g), 0);
    let (q, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local && q != g, "another requested mask asks the server");
    assert_eq!(w.nt_close(q), 0);
    let (g2, local) = w.open(PSEUDO_SELF, GENERIC_READ, 0);
    assert!(local && g2 == g);
    let (q2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(local && q2 == q);
    assert_eq!((w.nt_close(g2), w.nt_close(q2)), (0, 0));
}

#[test]
fn read_only_rights_are_kept() {
    let mut w = world(F_ON);
    for r in [TOKEN_QUERY, TOKEN_QUERY | 0x10, TOKEN_QUERY | 0x2_0000] {
        let (h, local) = w.open(PSEUDO_SELF, r, 0);
        assert!(!local);
        assert_eq!(w.nt_close(h), 0);
        let (h2, local) = w.open(PSEUDO_SELF, r, 0);
        assert!(local && h2 == h, "access {r:#x}");
        assert_eq!(w.nt_close(h2), 0);
        assert_eq!(w.nt_close(h2), STATUS_INVALID_HANDLE);
        w.bump_epoch();
    }
    for r in [
        TOKEN_QUERY | 2,
        TOKEN_QUERY | 4,
        TOKEN_QUERY | 0x40,
        TOKEN_QUERY | 0x4_0000,
        0xf_01ff,
    ] {
        let (h, _) = w.open(PSEUDO_SELF, r, 0);
        assert_eq!(w.nt_close(h), 0);
        assert!(!w.open(PSEUDO_SELF, r, 0).1, "access {r:#x} is never kept");
    }
}

#[test]
fn tagged_handles_are_the_same_handle() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    assert_eq!(
        w.nt_close(h | 1),
        STATUS_INVALID_HANDLE,
        "the tag bits name the same handle"
    );
    assert!(kept(h | 2));
    let mut buf = [0u8; 64];
    let mut ret = 0u32;
    let mut t = token::Ticket::default();
    // SAFETY: live locals.
    let r = unsafe {
        token::vmm_tok_query(
            h | 3,
            token::class::USER,
            buf.as_mut_ptr(),
            64,
            &mut ret,
            &mut t,
        )
    };
    assert_eq!((r, t.status), (1, STATUS_INVALID_HANDLE));
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(local && h2 == h);
    assert_eq!(vmm_tokopen_close(h2 | 3), 1, "kept through a tagged value");
}

#[test]
fn double_close_while_the_table_is_busy_is_invalid() {
    // A double close while the table is busy is not queued by K2 (the kept handle is
    // hidden from every fast path) and the server refuses it as a closed handle; the handle stays
    // kept (before the fix K2 queued it and the server really closed it)
    let mut w = world(F_ON);
    w.flags = F_DEFER;
    let h = kept_handle(&mut w);
    TABLE.lock.store(true, Ordering::Release);
    assert_eq!(vmm_tokopen_close(h), 0);
    let mut fd = -2;
    // SAFETY: fd is a live i32.
    let r = unsafe { super::super::vmm_nt_close(h, &mut fd) };
    TABLE.lock.store(false, Ordering::Release);
    assert_eq!(r, 0, "not queued: K2 does not see a hidden handle");
    assert_eq!(w.server_close(h), STATUS_INVALID_HANDLE);
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(local && h2 == h, "still kept");
    assert_eq!(w.p.drain(), 0, "nothing queued");
}

#[test]
fn table_full_of_stale_records_recovers() {
    let mut w = world(F_ON);
    let hs: Vec<u32> = (0..SLOTS)
        .map(|_| w.open(PSEUDO_SELF, TOKEN_QUERY, 0).0)
        .collect();
    // every close missed the table (another process closed them, or the table was busy)
    for &h in &hs {
        assert_eq!(w.p.close(h), 0);
    }
    let learnt = counter(ctr::LEARNT);
    let (h, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert_eq!(counter(ctr::LEARNT), learnt + 1, "stale records made room");
    assert_eq!(w.nt_close(h), 0);
    assert!(w.open(PSEUDO_SELF, TOKEN_QUERY, 0).1);
}

#[test]
fn older_server_without_the_sd_hook_keeps_nothing() {
    let g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env_with(FEAT_PUSH_FD | FEAT_CLOSE_QUEUE | FEAT_TOKEN_EPOCH);
    let p = Proc::new(0x64);
    client(&e, &p);
    set_switches_for_tests(F_ON);
    reset_for_tests();
    let mut w = World {
        e,
        p,
        flags: 0,
        _g: g,
    };
    let (h, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(w.nt_close(h), 0);
    assert!(w.p.closed.contains(&index_of(h).unwrap()));
    assert!(!w.open(PSEUDO_SELF, TOKEN_QUERY, 0).1);
    assert_eq!(counter(ctr::LEARNT), 0);
}

#[test]
fn the_sd_hook_is_recorded_for_the_mirror() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    writer::vmm_ht_token_sd_hooked();
    assert_ne!(
        writer::token_sd_hooked_for_tests(),
        0,
        "vmm_ht_init then announces FEAT_TOKEN_SD"
    );
}

#[test]
fn the_switch_alone_answers_token_user_only() {
    let mut w = world(F_ON);
    token::set_switches_for_tests(token::F_ON | token::F_USER);
    let (h, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    learn_user(h);
    assert!(query_local(h));
    let mut buf = [0u8; 64];
    let mut ret = 0u32;
    let mut t = token::Ticket::default();
    // SAFETY: live locals.
    let r = unsafe {
        token::vmm_tok_query(
            h,
            token::class::GROUPS,
            buf.as_mut_ptr(),
            64,
            &mut ret,
            &mut t,
        )
    };
    assert_eq!(
        (r, t.flags),
        (0, 0),
        "groups go to the server and are not learnt"
    );
}

/// The registry server's token request (patch 0046 vmmsrv_token) opens the process token twice
/// and closes both with a raw server close (it may run under fd_cache_mutex); the TOK1 glue asks
/// vmm_tokopen_close first, so both stay kept and the next request opens nothing.
#[test]
fn registry_server_token_request_keeps_both_handles() {
    let mut w = world(F_ON);
    let raw_close = |w: &mut World, h: u32| {
        if vmm_tokopen_close(h) == 0 {
            assert_eq!(w.p.close(h), 0);
        }
    };
    let (a, la) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    let (b, lb) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!la && !lb && a != b);
    raw_close(&mut w, a);
    raw_close(&mut w, b);
    assert!(w.p.closed.is_empty());
    for _ in 0..3 {
        let (x, lx) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
        let (y, ly) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
        assert!(lx && ly && x != y, "both opens answered here");
        raw_close(&mut w, x);
        raw_close(&mut w, y);
    }
    assert_eq!(counter(ctr::LOCAL), 6);
    assert_eq!(counter(ctr::LEARNT), 2);
    assert!(w.p.closed.is_empty());
}

/// NtOpenThreadTokenEx as the glue runs it: (the local status or 0, *predicted).
fn thread_open(thread: u32) -> (u32, u32) {
    let mut p = 7u32;
    // SAFETY: p is a live local.
    let r = unsafe { vmm_tokopen_thread(thread, &mut p) };
    (r, p)
}

/// The caller's own thread token while no thread impersonates: STATUS_NO_TOKEN with no request.
/// Another thread's handle, an impersonating thread anywhere, verify mode and the switch off all
/// ask the server.
#[test]
fn own_thread_without_impersonation_has_no_token() {
    let _w = world(F_ON);
    let mut imp = Imp(0);
    assert_eq!(thread_open(PSEUDO_THREAD), (STATUS_NO_TOKEN, 0));
    assert_eq!(
        thread_open(0x48),
        (0, 0),
        "a real thread handle: the server"
    );
    imp.add(1);
    assert_eq!(thread_open(PSEUDO_THREAD), (0, 0), "a thread impersonates");
    imp.add(-1);
    assert_eq!(thread_open(PSEUDO_THREAD), (STATUS_NO_TOKEN, 0));
    set_switches_for_tests(F_ON | F_VERIFY);
    assert_eq!(
        thread_open(PSEUDO_THREAD),
        (0, 1),
        "verify mode: the server, predicted"
    );
    set_switches_for_tests(0);
    assert_eq!(
        thread_open(PSEUDO_THREAD),
        (0, 0),
        "switched off: the server"
    );
    assert_eq!(
        (
            counter(ctr::T_OPEN),
            counter(ctr::T_LOCAL),
            counter(ctr::T_SERVER)
        ),
        (6, 2, 4)
    );
}

/// Verify mode compares the prediction with the server's status: a match counts verified, a
/// difference vdiff, and a count that moved between the two voids the comparison.
#[test]
fn verify_mode_compares_the_thread_answer() {
    let _w = world(F_ON | F_VERIFY);
    let mut imp = Imp(0);
    let (r, p) = thread_open(PSEUDO_THREAD);
    assert_eq!((r, p), (0, 1));
    vmm_tokopen_thread_done(p, STATUS_NO_TOKEN);
    assert_eq!((counter(ctr::T_VERIFIED), counter(ctr::VDIFF)), (1, 0));
    vmm_tokopen_thread_done(p, 0);
    assert_eq!(
        (counter(ctr::T_VERIFIED), counter(ctr::VDIFF)),
        (2, 1),
        "a token: a difference"
    );
    imp.add(1);
    vmm_tokopen_thread_done(p, 0);
    assert_eq!(counter(ctr::T_VERIFIED), 2, "the count moved: void");
    let (_, p) = thread_open(PSEUDO_THREAD);
    assert_eq!(p, 0, "nothing predicted while a thread impersonates");
    imp.add(-1);
    vmm_tokopen_thread_done(0, 0);
    assert_eq!(
        counter(ctr::VDIFF),
        1,
        "nothing predicted: nothing compared"
    );
}

/// The census line fits PIPE_BUF with every counter at ten million, ends in a newline, and names
/// each counter without its module prefix.
#[test]
fn census_line_fits_one_atomic_pipe_write() {
    let _w = world(F_ON);
    for c in &COUNTERS.0 {
        c.store(10_000_000, Ordering::Relaxed);
    }
    let b = census_line();
    let line = core::str::from_utf8(b.as_bytes()).unwrap();
    assert!(
        line.len() <= 512 && line.ends_with('\n'),
        "{} bytes",
        line.len()
    );
    assert!(line.starts_with("vmmate-nt: tok1 pid "));
    for n in ctr::NAMES {
        let short = n.strip_prefix("tokopen-").unwrap();
        assert!(
            line.contains(&format!(" {short} 10000000")),
            "{short} in {line}"
        );
    }
}

/// A server without TOK1's glue (no FEAT_TOKEN_SD) answers every thread open.
#[test]
fn older_server_answers_thread_opens() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env_with(FEAT_PUSH_FD | FEAT_CLOSE_QUEUE | FEAT_TOKEN_EPOCH);
    let p = Proc::new(0x60);
    client(&e, &p);
    set_switches_for_tests(F_ON);
    reset_for_tests();
    assert_eq!(thread_open(PSEUDO_THREAD), (0, 0));
}

/// The census counters say why an open was not answered here, in both arms.
#[test]
fn census_counts_each_miss_reason() {
    let mut w = world(F_ON);
    let (h, _) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert_eq!(counter(ctr::MISS_NONE), 1, "nothing kept yet");
    assert_eq!(w.nt_close(h), 0);
    let (q, _) = w.open(PSEUDO_SELF, TOKEN_QUERY | 0x10, 0);
    assert_eq!(
        counter(ctr::MISS_REQ),
        1,
        "only a kept handle of another mask"
    );
    assert_eq!(w.nt_close(q), 0);
    let _ = w.open(0x44, TOKEN_QUERY, 0);
    let _ = w.open(PSEUDO_SELF, TOKEN_QUERY, OBJ_INHERIT);
    assert_eq!(counter(ctr::NOTSELF), 2);
    let _ = w.open(PSEUDO_SELF, TOKEN_QUERY | 0x20, 0);
    assert_eq!(
        counter(ctr::NOKEEP),
        1,
        "TOKEN_ADJUST_PRIVILEGES is never recorded"
    );
    let mut out = 0u32;
    let mut t = OpenTicket::default();
    // SAFETY: live locals.
    let r = unsafe { vmm_tokopen_open(PSEUDO_SELF, TOKEN_QUERY | 0x2_0000, 0, &mut out, &mut t) };
    assert_eq!(r, 0);
    w.bump_epoch();
    let late = w.p.alloc(PROC_TOKEN, TOKEN_QUERY | 0x2_0000, ty::TOKEN, 0);
    // SAFETY: t came from vmm_tokopen_open.
    unsafe { vmm_tokopen_opened(&t, 0, late) };
    assert_eq!(
        counter(ctr::NOREC),
        1,
        "granted before a change: not recorded"
    );
    let seen = counter(ctr::EPOCHS);
    let _ = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert_eq!(
        counter(ctr::EPOCHS),
        seen + 1,
        "the next open saw the new epoch"
    );
    assert_eq!(counter(ctr::OPEN), 7);
    set_switches_for_tests(0);
    let _ = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert_eq!(counter(ctr::OPEN), 8, "the off arm counts its opens too");
}

/// A kept handle is closed to every request until it is handed out again. The server's
/// get_handle refuses it (any call, another process's DuplicateHandle, a second close) and every
/// fast path treats it as closed; the open that hands it out makes it reachable again before the
/// program has it. Before the fix only NtClose and NtQueryInformationToken checked the table.
#[test]
fn a_kept_handle_is_closed_to_every_request() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    assert!(super::super::live(h).is_none(), "no fast path reaches it");
    assert!(w.hidden_at_server(h, 0), "every request is refused");
    assert!(w.hidden_at_server(h, 1), "a second close too");
    assert_eq!(w.server_close(h), STATUS_INVALID_HANDLE);
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(local && h2 == h);
    assert!(super::super::live(h).is_some(), "handed out: reachable");
    assert!(!w.hidden_at_server(h, 0));
}

/// L2: a stale kept handle is drained through the close queue: hidden from everything but a
/// close from its process or its queue, which the server lets through; the slot names one
/// allocation only, so a new handle at the same index is never refused.
#[test]
fn a_drained_handle_only_closes() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    w.bump_epoch();
    w.drain();
    assert_eq!(counter(ctr::DRAINED), 1);
    assert_eq!(KEPT.load(Ordering::Relaxed), 0);
    assert!(super::super::live(h).is_none());
    assert!(w.hidden_at_server(h, 0), "only the close goes through");
    assert!(!w.hidden_at_server(h, 1));
    assert_eq!(w.apply_queue(), 1, "the queued close, by generation");
    assert_eq!(w.p.closed, vec![index_of(h).unwrap()]);
    let h2 = w.p.alloc(0x7100, TOKEN_QUERY, ty::TOKEN, 0);
    assert_eq!(h2, h, "the index is reused");
    assert!(!w.hidden_at_server(h2, 0) && super::super::live(h2).is_some());
}

/// The program's racing second close of a handle that is being drained,
/// followed by a reuse of the index, cannot make the drain close the new handle. The drain's
/// close carries the generation (the close queue), every request applies the queue first, and no
/// close without a generation is sent. Before the fix the drain returned the handle value for a
/// plain NtClose, which closed whatever the index named by then.
#[test]
fn a_racing_second_close_cannot_redirect_the_drain() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    w.bump_epoch();
    w.drain();
    // the program's second close reaches the server while the slot is marked closing: the queue
    // is applied first, so the drained handle is gone and this close finds nothing
    assert_eq!(vmm_tokopen_close(h), 0, "no longer in the table");
    assert_eq!(w.server_close(h), STATUS_INVALID_HANDLE);
    assert_eq!(w.p.closed, vec![index_of(h).unwrap()], "closed once");
    // the index goes to a new handle, which nothing closes behind the program's back
    let ev = w.p.alloc(0x9000, 0x1f_0003, ty::EVENT, 0);
    assert_eq!(ev, h, "the index is reused");
    w.drain();
    assert_eq!(w.apply_queue(), 0, "nothing left to apply");
    assert!(super::super::live(ev).is_some());
    // and a queue entry that outlived its allocation is refused by its generation
    let i = index_of(h).unwrap();
    let old = super::super::mirror::entry(i).unwrap().hgen - 1;
    assert!(super::super::mirror::enqueue(i, old).is_some());
    assert_eq!(w.apply_queue(), 0, "a stale generation closes nothing");
    assert!(super::super::live(ev).is_some());
}

/// L1, the second close wins the race: it reaches the server in the window where the slot is
/// marked closing and nothing was applied yet (here: the server closes without a queue pass).
/// It closes that same allocation; after the index is reused, the queued entry closes nothing.
#[test]
fn a_second_close_that_wins_closes_the_same_handle_only() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    w.bump_epoch();
    w.drain();
    assert!(
        !w.hidden_at_server(h, 1),
        "marked: a close from its process passes"
    );
    assert_eq!(
        w.p.close(h),
        0,
        "the program's second close, before any queue pass"
    );
    let ev = w.p.alloc(0x9100, 0x1f_0003, ty::EVENT, 0);
    assert_eq!(ev, h, "the index is reused");
    assert_eq!(
        w.apply_queue(),
        0,
        "the queued close names the old generation"
    );
    assert!(super::super::live(ev).is_some());
    assert_eq!(w.p.closed, vec![index_of(h).unwrap()], "one close in all");
}

/// L1: with the close queue full the stale handle stays kept and hidden (never handed out, never
/// closed without a generation) and drains at a later close.
#[test]
fn a_full_queue_leaves_the_stale_handle_kept() {
    let mut w = world(F_ON);
    let h = kept_handle(&mut w);
    let i = index_of(h).unwrap();
    let v = super::super::mirror::view().unwrap();
    let q = View::queue(w.p.region);
    for s in 1..=QUEUE_SLOTS {
        // entries of a generation nothing has: the server skips them
        v.a64(q + s * 8)
            .unwrap()
            .store(((REGION_ENTRIES as u64) << 32) | 0xffff, Ordering::Relaxed);
    }
    v.a64(H_DIRTY + (w.p.region / 64) * 8)
        .unwrap()
        .fetch_or(1 << (w.p.region % 64), Ordering::SeqCst);
    v.a32(H_PENDING).unwrap().store(1, Ordering::SeqCst);
    w.bump_epoch();
    w.drain();
    assert_eq!(counter(ctr::DRAINED), 0);
    assert_eq!(KEPT.load(Ordering::Relaxed), 1, "still kept");
    assert!(
        w.hidden_at_server(h, 0) && w.hidden_at_server(h, 1),
        "hidden, not marked"
    );
    let (h2, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local && h2 != h, "a stale handle is never handed out");
    w.drain();
    assert_eq!(counter(ctr::DRAINED), 1, "the queue had room again");
    assert_eq!(w.apply_queue(), 1);
    assert!(w.p.closed.contains(&i));
}

/// L1: a server that does not apply the close queue keeps nothing (there would be no way to
/// close a stale kept handle by generation).
#[test]
fn a_server_without_the_close_queue_keeps_nothing() {
    let g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let e = env_with(FEAT_PUSH_FD | FEAT_TOKEN_EPOCH | FEAT_TOKEN_SD);
    let p = Proc::new(0x66);
    client(&e, &p);
    set_switches_for_tests(F_ON);
    reset_for_tests();
    let mut w = World {
        e,
        p,
        flags: 0,
        _g: g,
    };
    let (h, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(w.nt_close(h), 0);
    assert!(w.p.closed.contains(&index_of(h).unwrap()));
    assert_eq!((counter(ctr::LEARNT), counter(ctr::KEPT)), (0, 0));
    assert_eq!(
        thread_open(PSEUDO_THREAD).0,
        0,
        "thread opens ask the server too"
    );
}

/// A process the server already gave up on (its region belongs to another
/// process) writes no hidden slot: its close is not kept.
#[test]
fn a_process_that_lost_its_region_hides_nothing() {
    let mut w = world(F_ON);
    let (h, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    let v = super::super::mirror::view().unwrap();
    let owner = v.a64(View::queue(w.p.region)).unwrap();
    let pid = owner.swap(0x999, Ordering::Release);
    assert_eq!(vmm_tokopen_close(h), 0, "not kept");
    for s in 0..HIDDEN_SLOTS {
        assert_eq!(
            v.a64(View::hidden(w.p.region, s))
                .unwrap()
                .load(Ordering::Relaxed),
            0,
            "slot {s} of a region that is no longer ours"
        );
    }
    owner.store(pid, Ordering::Release);
}

/// L2: with every hidden slot taken by live allocations, a close is not kept (the server closes
/// it); a new process in a reused region starts with empty slots.
#[test]
fn hidden_slots_are_bounded_and_reset_per_process() {
    let mut w = world(F_ON);
    let others: Vec<u32> = (0..HIDDEN_SLOTS)
        .map(|_| w.p.alloc(0x7200, TOKEN_QUERY, ty::TOKEN, 0))
        .collect();
    let v = super::super::mirror::view().unwrap();
    for (s, o) in others.iter().enumerate() {
        let i = index_of(*o).unwrap();
        let g = super::super::mirror::entry(i).unwrap().hgen;
        v.a64(View::hidden(w.p.region, s))
            .unwrap()
            .store(((i as u64 + 1) << 32) | g as u64, Ordering::Release);
    }
    let (h, local) = w.open(PSEUDO_SELF, TOKEN_QUERY, 0);
    assert!(!local);
    assert_eq!(w.nt_close(h), 0);
    assert_eq!(counter(ctr::KEPT), 0, "no slot: closed at the server");
    assert!(w.p.close(h) == STATUS_INVALID_HANDLE, "really closed");
    // every other region's slots hold an old process's values: the next process's are empty
    for r in (0..REGIONS).filter(|r| *r != w.p.region) {
        for s in 0..HIDDEN_SLOTS {
            v.a64(View::hidden(r, s))
                .unwrap()
                .store(!0, Ordering::Relaxed);
        }
    }
    let q = writer::proc_new(0x61).expect("a region");
    for s in 0..HIDDEN_SLOTS {
        assert_eq!(
            v.a64(View::hidden(q, s)).unwrap().load(Ordering::Relaxed),
            0
        );
    }
    writer::proc_gone(q, 0x61);
}
