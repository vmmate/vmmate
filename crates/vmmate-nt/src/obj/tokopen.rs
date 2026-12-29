// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! TOK1 (docs/designs/tok1-token-open.md): the process token opened again from a kept handle.
//!
//! Wine's msi.dll asks for the user SID on every registry lookup (dlls/msi/registry.c
//! `get_user_sid`: `OpenProcessToken`, `GetTokenInformation(TokenUser)`, `CloseHandle`), about 935 times a
//! second through an MSI install. K7b ([`super::token`]) answers the query; this module
//! makes the open and the close free: an `NtOpenProcessTokenEx(GetCurrentProcess(), R, 0)` the server
//! answered is recorded, and when the program closes that handle while nothing a fresh open
//! depends on has changed, ntdll's NtClose keeps it open (at most [`KEEP_MAX`]). The next identical
//! open gets it back without a request.
//!
//! **When a kept handle is handed out.** The server's answer to `open_token(-1, R, 0)` depends on
//! which token is the process's primary token, R, the token object's security descriptor and the
//! caller's effective token (server/token.c `open_token`, `alloc_handle`, `check_object_access`). A kept
//! handle is handed out only when: the request is the current-process pseudo handle with no
//! attributes and the recorded R; no thread anywhere impersonates (`W_TOKEN_IMP` 0, so the caller's
//! effective token is the process token); `W_TOKEN_EPOCH` is the epoch at which the server granted that
//! open (every input above bumps it: primary token, privileges, default DACL, impersonation in
//! patch 0025, the token's SD in TOK1's glue, announced as `FEAT_TOKEN_SD`); the handle carries
//! read-only rights only ([`KEEPABLE`]); and the handle's mirror entry (read through
//! [`super::live`], which also refuses a handle whose K2 close is queued) still has the recorded
//! generation, type, object and access, reserved bits included (so it is neither inheritable nor
//! protected, and was not closed or changed behind our back). An entry that no longer matches is
//! forgotten, never closed by us: its value may name another object now.
//!
//! **Closes.** A recorded handle the program closes is kept when its entry still matches, the epoch
//! has not moved and there is room; a second close of a kept handle returns STATUS_INVALID_HANDLE
//! (as Windows), as does a token query on it ([`super::token::vmm_tok_query`]). Kept handles the epoch
//! made stale are closed through the server at the next open ([`vmm_tokopen_stale`]).
//!
//! **Switches.** Default on, with K7b's query cache: `VMMATE_TOKEN_FAST=0`,
//! `VMMATE_NT_OFF=NtOpenProcessTokenEx` or `VMMATE_NT_OBJ=0` turns it off. Verify mode
//! (`VMMATE_NT_VERIFY=NtOpenProcessTokenEx` or `OBJ`): every open goes to the server, and the kept handle
//! that would have been handed out is compared with the server's answer (object and access).

use super::layout::{self, FEAT_TOKEN_SD, HIDDEN_CLOSING, HIDDEN_SLOTS, View};
use super::token;
use crate::family::Family;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// `GetCurrentProcess()` as the server sees it.
pub const PSEUDO_SELF: u32 = 0xffff_ffff;
/// `GetCurrentThread()` as the server sees it.
pub const PSEUDO_THREAD: u32 = 0xffff_fffe;
/// The server's answer to a thread-token open of a thread without a token.
pub const STATUS_NO_TOKEN: u32 = 0xc000_007c;
/// Handles recorded at once (issued and kept).
pub const SLOTS: usize = 8;
/// Handles kept open after the program closed them (msi's loop holds one at a time).
pub const KEEP_MAX: usize = 2;
/// The only access a recorded handle may carry: read-only rights (TOKEN_QUERY,
/// TOKEN_QUERY_SOURCE, READ_CONTROL), no reserved (inherit, protect) bit. A kept handle that a
/// buggy program uses after its close can then read the token and nothing more.
pub const KEEPABLE: u32 = 0x8 | 0x10 | 0x2_0000;

/// A handle value without NT's two tag bits (the server ignores them, as [`super::index_of`]).
#[inline]
fn norm(handle: u32) -> u32 {
    handle & !3
}

/// The token words (epoch, impersonating threads) when the server also announces that it counts
/// security-descriptor changes of tokens and honours the hidden slots (`FEAT_TOKEN_SD`: TOK1's
/// glue, and the token fast path on in the server's own configuration) and applies the close
/// queue, through which stale kept handles close by generation (`FEAT_CLOSE_QUEUE`): under any
/// other server (an older one still running, one with the switch off) nothing is kept here.
/// Only the server's feature counts: the drain queues its kept handles also when this process
/// queues none of the program's closes (`VMMATE_NT_OFF=NtClose`, NtClose verify mode).
fn words() -> Option<(u64, u32)> {
    const NEED: u32 = FEAT_TOKEN_SD | layout::FEAT_CLOSE_QUEUE;
    if super::mirror::features() & NEED != NEED {
        return None;
    }
    token::words().map(|(e, _, i)| (e, i))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Free,
    /// returned to the program by an open (the server's or ours)
    Issued,
    /// closed by the program, kept open for the next open
    Kept,
}

#[derive(Clone, Copy)]
struct Slot {
    state: State,
    handle: u32,
    hgen: u32,
    obj: u64,
    /// the mirror's access word (granted access, no reserved bits)
    granted: u32,
    /// the requested access of the open that granted it
    req: u32,
    /// `W_TOKEN_EPOCH` when the server granted it
    epoch: u64,
}

const FREE: Slot = Slot {
    state: State::Free,
    handle: 0,
    hgen: 0,
    obj: 0,
    granted: 0,
    req: 0,
    epoch: 0,
};

/// The table on its own cache lines (128 bytes on Apple Silicon), apart from the counters.
#[repr(C, align(128))]
struct Table {
    lock: AtomicBool,
    s: UnsafeCell<[Slot; SLOTS]>,
}

// SAFETY: `s` is only touched while `lock` is held.
unsafe impl Sync for Table {}

static TABLE: Table = Table {
    lock: AtomicBool::new(false),
    s: UnsafeCell::new([FREE; SLOTS]),
};
/// Slots not free / kept (hints for the fast paths, exact while the lock is held).
static TRACKED: AtomicU32 = AtomicU32::new(0);
static KEPT: AtomicU32 = AtomicU32::new(0);

/// Runs `f` on the slots under the try-lock; None when another thread (or a signal handler on
/// this one) holds it: the caller takes the server path.
fn with_table<R>(f: impl FnOnce(&mut [Slot; SLOTS]) -> R) -> Option<R> {
    // kill-safe: a thread ended inside would turn the table off for the process's life
    let _held = crate::sync::signals::Held::new();
    if TABLE
        .lock
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return None;
    }
    // SAFETY: the lock is held.
    let s = unsafe { &mut *TABLE.s.get() };
    let r = f(s);
    let tracked = s.iter().filter(|x| x.state != State::Free).count();
    let kept = s.iter().filter(|x| x.state == State::Kept).count();
    TRACKED.store(tracked as u32, Ordering::Relaxed);
    KEPT.store(kept as u32, Ordering::Relaxed);
    TABLE.lock.store(false, Ordering::Release);
    Some(r)
}

/// Whether the slot's handle still names what the server gave us: same generation, a live TOKEN
/// entry of the same object with exactly the recorded access (no reserved bit set since).
fn still_ours(s: &Slot) -> bool {
    matches!(super::live_kept(s.handle), Some(e) if e.live()
        && e.hgen == s.hgen
        && e.ty == layout::ty::TOKEN
        && e.obj == s.obj
        && e.access == s.granted)
}

// ------------------------------------------------------------------ hidden slots

/// Set once this process hid a handle: until then [`hidden`] reads nothing.
static EVER_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Runs `f` on each of this process's hidden slots in the mirror (the region's client writes them,
/// the server reads them in `get_handle`, [`super::writer::vmm_ht_hidden`]) until it returns true.
/// Writers ([`hide`], [`reslot`]) first check that the process still owns its region
/// (`mirror::owns_region`, as the close queue does): a process the server already gave up on
/// must not write slots of a region handed to another process.
fn any_slot(mut f: impl FnMut(&AtomicU64) -> bool) -> bool {
    let (Some(v), Some(r)) = (super::mirror::view(), super::mirror::region()) else {
        return false;
    };
    (0..HIDDEN_SLOTS).any(|s| v.a64(View::hidden(r, s)).is_some_and(&mut f))
}

fn slot_word(handle: u32, hgen: u32) -> Option<u64> {
    super::index_of(handle).map(|i| ((i as u64 + 1) << 32) | hgen as u64)
}

/// Whether handle index `index` of generation `hgen` is one this process keeps hidden (kept, or
/// being closed through the server): every fast path treats it as closed ([`super::live`]).
#[inline]
pub fn hidden(index: usize, hgen: u32) -> bool {
    if !EVER_HIDDEN.load(Ordering::Relaxed) {
        return false;
    }
    let w = ((index as u64 + 1) << 32) | hgen as u64;
    any_slot(|a| a.load(Ordering::Acquire) & !HIDDEN_CLOSING == w)
}

/// Hides a kept handle from every request before its close returns (under the table lock):
/// false when no slot is free (the close goes to the server). A slot is free when it is empty or
/// names an allocation that is gone (its entry closed or reused).
fn hide(handle: u32, hgen: u32) -> bool {
    let Some(w) = slot_word(handle, hgen) else {
        return false;
    };
    if !super::mirror::owns_region() {
        return false;
    }
    EVER_HIDDEN.store(true, Ordering::Relaxed);
    any_slot(|a| {
        let cur = a.load(Ordering::Acquire);
        let gone = cur == 0 || {
            let i = (((cur & !HIDDEN_CLOSING) >> 32) as usize).wrapping_sub(1);
            !super::mirror::entry(i).is_some_and(|e| e.live() && e.hgen == cur as u32)
        };
        gone && a
            .compare_exchange(cur, w, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    })
}

/// Sets the slot naming `(handle, hgen)` to `to(old)`: 0 to hand it out or forget it,
/// `old | HIDDEN_CLOSING` to close it through the server.
fn reslot(handle: u32, hgen: u32, to: impl Fn(u64) -> u64) {
    let Some(w) = slot_word(handle, hgen) else {
        return;
    };
    if !super::mirror::owns_region() {
        return;
    }
    any_slot(|a| {
        let cur = a.load(Ordering::Acquire);
        if cur & !HIDDEN_CLOSING == w {
            a.store(to(cur), Ordering::Release);
        }
        false
    });
}

/// Frees a table slot; a kept handle's hidden slot is emptied with it.
fn free(x: &mut Slot) {
    if x.state == State::Kept {
        reslot(x.handle, x.hgen, |_| 0);
    }
    *x = FREE;
}

// ------------------------------------------------------------------ switches and counters

pub const F_ON: u32 = 1;
pub const F_VERIFY: u32 = 2;
const DECIDED: u32 = 0x8000_0000;
static SWITCHES: AtomicU32 = AtomicU32::new(0);

/// The switches from the configuration (pure; tested).
pub fn decide(cfg: &crate::config::Config) -> u32 {
    if !cfg.token_fast || !cfg.routes_to_rust(b"NtOpenProcessTokenEx", Family::Obj) {
        return 0;
    }
    F_ON | if cfg.token_verify || cfg.verifies(b"NtOpenProcessTokenEx", Family::Obj) {
        F_VERIFY
    } else {
        0
    }
}

fn switches() -> u32 {
    let s = SWITCHES.load(Ordering::Relaxed);
    if s & DECIDED != 0 {
        return s & !DECIDED;
    }
    let cfg = crate::config();
    let s = decide(cfg);
    if SWITCHES.swap(s | DECIDED, Ordering::Relaxed) & DECIDED == 0 && cfg.token_census {
        // SAFETY: registering a plain extern "C" function, once.
        unsafe { libc::atexit(print_census) };
    }
    s
}

/// TOK1's census at exit (`VMMATE_TOKEN_FAST` set to any value): the switch as decided, the token
/// counters this process sees now, and every counter below, so an A/B shows in both arms that the
/// variable reached the process and which opens missed the stash and why.
/// The census line: at most PIPE_BUF (512 on macOS) bytes, newline included.
fn census_line() -> crate::log::Buf<CENSUS_MAX> {
    use core::fmt::Write;
    let mut b = crate::log::Buf::<CENSUS_MAX>::new();
    let w = words();
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() };
    let _ = write!(
        b,
        "vmmate-nt: tok1 pid {pid}: switch {} words {} epoch {} imp {}",
        switches(),
        u8::from(w.is_some()),
        w.map_or(0, |(e, _)| e),
        w.map_or(0, |(_, i)| i)
    );
    for (i, n) in ctr::NAMES.iter().enumerate() {
        let _ = write!(
            b,
            " {} {}",
            n.strip_prefix("tokopen-").unwrap_or(n),
            counter(i)
        );
    }
    b.len = b.len.min(CENSUS_MAX - 1);
    b.buf[b.len] = b'\n';
    b.len += 1;
    b
}

/// Writes the census line only when stderr takes it at once: a full pipe nobody drains never holds
/// the exit (POLLOUT on a pipe means at least PIPE_BUF bytes free, and the line is no longer).
extern "C" fn print_census() {
    let b = census_line();
    let mut p = libc::pollfd {
        fd: 2,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one pollfd on the stack; a write of an owned buffer, its result ignored.
    unsafe {
        if libc::poll(&mut p, 1, 0) == 1 && p.revents & libc::POLLOUT != 0 {
            let _ = libc::write(2, b.buf.as_ptr().cast(), b.len);
        }
    }
}

/// The census line's longest form (PIPE_BUF on macOS, the smallest of the hosts).
const CENSUS_MAX: usize = 512;

#[cfg(test)]
pub fn set_switches_for_tests(s: u32) {
    SWITCHES.store(s | DECIDED, Ordering::Relaxed);
}

pub mod ctr {
    pub const LOCAL: usize = 0;
    pub const SERVER: usize = 1;
    pub const LEARNT: usize = 2;
    pub const KEPT: usize = 3;
    pub const INVALID: usize = 4;
    pub const DRAINED: usize = 5;
    pub const FORGOT: usize = 6;
    pub const IMP: usize = 7;
    pub const VERIFIED: usize = 8;
    pub const VDIFF: usize = 9;
    /// process-token opens seen (both arms), and why one was not answered here
    pub const OPEN: usize = 10;
    pub const NOTSELF: usize = 11;
    pub const NOWORDS: usize = 12;
    pub const MISS_NONE: usize = 13;
    pub const MISS_REQ: usize = 14;
    /// server answers not recorded: the counters moved / not a read-only token handle
    pub const NOREC: usize = 15;
    pub const NOKEEP: usize = 16;
    /// token epoch changes seen between opens
    pub const EPOCHS: usize = 17;
    /// thread-token opens seen (both arms), answered here (STATUS_NO_TOKEN), sent to the server
    pub const T_OPEN: usize = 18;
    pub const T_LOCAL: usize = 19;
    pub const T_SERVER: usize = 20;
    /// verify mode: thread-token answers compared with the server's (a difference bumps VDIFF)
    pub const T_VERIFIED: usize = 21;
    pub const N: usize = 22;
    pub const NAMES: [&str; N] = [
        "tokopen-local",
        "tokopen-server",
        "tokopen-learnt",
        "tokopen-kept",
        "tokopen-invalid",
        "tokopen-drained",
        "tokopen-forgot",
        "tokopen-imp",
        "tokopen-verified",
        "tokopen-vdiff",
        "tokopen-open",
        "tokopen-notself",
        "tokopen-nowords",
        "tokopen-miss-none",
        "tokopen-miss-req",
        "tokopen-norec",
        "tokopen-nokeep",
        "tokopen-epochs",
        "tokopen-topen",
        "tokopen-tlocal",
        "tokopen-tserver",
        "tokopen-tverified",
    ];
}

#[repr(C, align(128))]
struct Counters([AtomicU64; ctr::N]);
static COUNTERS: Counters = Counters([const { AtomicU64::new(0) }; ctr::N]);
/// The token epoch the last open saw (for `ctr::EPOCHS`).
static LAST_EPOCH: AtomicU64 = AtomicU64::new(0);

fn bump(which: usize) {
    COUNTERS.0[which].fetch_add(1, Ordering::Relaxed);
}

pub fn counter(which: usize) -> u64 {
    COUNTERS.0[which].load(Ordering::Relaxed)
}

#[cfg(test)]
pub fn reset_for_tests() {
    with_table(|s| *s = [FREE; SLOTS]).expect("unlocked");
    for c in &COUNTERS.0 {
        c.store(0, Ordering::Relaxed);
    }
}

// ------------------------------------------------------------------ queries for other modules

/// Whether `handle` is one the program closed and this module keeps (its value is invalid to the
/// program). False when the table is busy (the server then answers on the live handle).
pub fn kept(handle: u32) -> bool {
    if KEPT.load(Ordering::Relaxed) == 0 {
        return false;
    }
    let handle = norm(handle);
    with_table(|s| {
        s.iter()
            .any(|x| x.state == State::Kept && x.handle == handle && still_ours(x))
    })
    .unwrap_or(false)
}

// ------------------------------------------------------------------ FFI for ntdll

/// What an open saw before its request (ntdll keeps it on its stack: `struct vmm_tokopen_ticket`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenTicket {
    pub epoch: u64,
    /// verify mode: the kept handle's object that would have been handed out
    pub obj: u64,
    pub req: u32,
    /// verify mode: its access
    pub granted: u32,
    /// T_* below
    pub flags: u32,
    pub pad: u32,
}

pub const T_LEARN: u32 = 1;
pub const T_PREDICTED: u32 = 2;

/// ntdll, `NtClose` before anything else: closes the kept handles the token's changes made stale.
/// Each is closed by generation: its hidden slot is marked
/// [`HIDDEN_CLOSING`] and `(index, generation)` goes into the process's close queue, which the
/// server applies before its next request and only to an entry that still has that generation
/// (writer.rs `take`); its `close_handle` lets the queue's close of a marked handle through.
/// So no close without a generation is ever sent for a kept handle, and a racing second close by
/// the program followed by a reuse of the index cannot make this drain close the new handle (a
/// second close that reaches the server between the mark and the queue's pending flag closes
/// that same allocation and returns success; the queued entry then dies by its generation). A
/// full queue leaves the handle kept (stale, hidden, never handed out) for a later call; its
/// mark is withdrawn at once (for those few instructions a close the program sends for that
/// value would pass at the server, which closes the kept handle itself and nothing else: the
/// table then forgets it, [`still_ours`]).
/// Always returns 0 (the glue's loop sends the returned handle to NtClose; there is none).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_tokopen_stale() -> u32 {
    if KEPT.load(Ordering::Relaxed) == 0 {
        return 0;
    }
    let now = words().map(|(e, _)| e);
    with_table(|s| {
        for x in s.iter_mut() {
            if x.state != State::Kept || now == Some(x.epoch) {
                continue;
            }
            if !still_ours(x) {
                free(x);
                bump(ctr::FORGOT);
                continue;
            }
            let Some(index) = super::index_of(x.handle) else {
                continue;
            };
            // marked first: the server refuses the queue's close of an unmarked hidden handle
            reslot(x.handle, x.hgen, |w| w | HIDDEN_CLOSING);
            if let Some(ring) = super::mirror::enqueue(index, x.hgen) {
                super::queued_bell(ring);
                *x = FREE;
                bump(ctr::DRAINED);
            } else {
                // no room (or the region is no longer ours): still kept and hidden
                reslot(x.handle, x.hgen, |w| w & !HIDDEN_CLOSING);
            }
        }
    });
    0
}

/// ntdll, `NtOpenProcessTokenEx(process, access, attributes, handle)` after the stale handles were
/// closed. Returns 1 when `*handle` is the answer (STATUS_SUCCESS), else 0 with `t` filled for
/// [`vmm_tokopen_opened`] after the server's answer.
///
/// # Safety
/// `handle` and `t` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tokopen_open(
    process: u32,
    access: u32,
    attributes: u32,
    handle: *mut u32,
    t: *mut OpenTicket,
) -> i32 {
    // SAFETY: t is writable (caller).
    let t = unsafe { &mut *t };
    *t = OpenTicket::default();
    bump(ctr::OPEN);
    let sw = switches();
    if sw & F_ON == 0 {
        return 0;
    }
    let server = |why: Option<usize>| {
        if let Some(w) = why {
            bump(w);
        }
        bump(ctr::SERVER);
        0
    };
    if process != PSEUDO_SELF || attributes != 0 {
        return server(Some(ctr::NOTSELF));
    }
    let Some((epoch, imp)) = words() else {
        return server(Some(ctr::NOWORDS));
    };
    if LAST_EPOCH.swap(epoch, Ordering::Relaxed) != epoch {
        bump(ctr::EPOCHS);
    }
    if imp != 0 {
        return server(Some(ctr::IMP));
    }
    *t = OpenTicket {
        epoch,
        req: access,
        flags: T_LEARN,
        ..OpenTicket::default()
    };
    let verify = sw & F_VERIFY != 0;
    let mut other_req = false;
    let found = with_table(|s| {
        for x in s.iter_mut() {
            if x.state == State::Kept && x.req != access {
                other_req = true;
            }
            if x.state != State::Kept || x.req != access || x.epoch != epoch {
                continue;
            }
            if !still_ours(x) {
                free(x);
                bump(ctr::FORGOT);
                continue;
            }
            if !verify {
                // reachable again before the program has it
                reslot(x.handle, x.hgen, |_| 0);
                x.state = State::Issued;
            }
            return Some((x.handle, x.obj, x.granted));
        }
        None
    })
    .flatten();
    let Some((h, obj, granted)) = found else {
        return server(Some(if other_req {
            ctr::MISS_REQ
        } else {
            ctr::MISS_NONE
        }));
    };
    if verify {
        t.obj = obj;
        t.granted = granted;
        t.flags |= T_PREDICTED;
        return server(None);
    }
    bump(ctr::LOCAL);
    // SAFETY: handle is writable (caller).
    unsafe { *handle = h };
    1
}

/// ntdll, after the server answered an open [`vmm_tokopen_open`] did not: compares a verify-mode
/// prediction, and records a granted handle when nothing an open depends on moved meanwhile.
///
/// # Safety
/// `t` came from [`vmm_tokopen_open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tokopen_opened(t: *const OpenTicket, status: u32, handle: u32) {
    // SAFETY: t is readable (caller).
    let t = unsafe { &*t };
    if t.flags & T_LEARN == 0 {
        return;
    }
    let entry = if status == 0 {
        super::live(handle)
    } else {
        None
    };
    if t.flags & T_PREDICTED != 0 {
        bump(ctr::VERIFIED);
        let same = entry
            .is_some_and(|e| e.ty == layout::ty::TOKEN && e.obj == t.obj && e.access == t.granted);
        if !same {
            bump(ctr::VDIFF);
            crate::log::line(format_args!(
                "verify NtOpenProcessTokenEx access {:#x}: kept object {:#x} access {:#x}, server status {:#x} object {:#x} access {:#x}",
                t.req,
                t.obj,
                t.granted,
                status,
                entry.map_or(0, |e| e.obj),
                entry.map_or(0, |e| e.access)
            ));
        }
    }
    let Some(e) = entry else { return };
    if !e.live() || e.ty != layout::ty::TOKEN || e.obj == 0 || e.access & !KEEPABLE != 0 {
        bump(ctr::NOKEEP);
        return;
    }
    match words() {
        Some((epoch, 0)) if epoch == t.epoch => {}
        _ => return bump(ctr::NOREC),
    }
    let handle = norm(handle);
    with_table(|s| {
        for x in s.iter_mut() {
            if x.state != State::Free && x.handle == handle {
                free(x);
            }
        }
        // a full table: records whose handle is no longer ours (closed or changed behind our
        // back, or closed while the table was busy) make room
        if !s.iter().any(|x| x.state == State::Free) {
            for x in s.iter_mut() {
                if !still_ours(x) {
                    free(x);
                    bump(ctr::FORGOT);
                }
            }
        }
        if let Some(x) = s.iter_mut().find(|x| x.state == State::Free) {
            *x = Slot {
                state: State::Issued,
                handle,
                hgen: e.hgen,
                obj: e.obj,
                granted: e.access,
                req: t.req,
                epoch: t.epoch,
            };
            bump(ctr::LEARNT);
        }
    });
}

/// ntdll, `NtOpenThreadTokenEx(thread, ...)`: STATUS_NO_TOKEN when the caller
/// asks for its own thread's token (`GetCurrentThread()`) while no thread anywhere impersonates, else
/// 0 for the server. The server answers that open from `thread->token` alone (server/token.c
/// `open_token`: no access check on the pseudo handle, access, self and attributes are used only
/// for a token it has), and patch 0025 raises `W_TOKEN_IMP` before any thread's token is set
/// (security_set_thread_token, the pipe path), so a 0 read here means the calling thread had no
/// token at that moment. Verify mode sends every one to the server and sets `*predicted` when this
/// answer would have been STATUS_NO_TOKEN, for [`vmm_tokopen_thread_done`] to compare.
///
/// # Safety
/// `predicted` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tokopen_thread(thread: u32, predicted: *mut u32) -> u32 {
    // SAFETY: predicted is writable (caller).
    unsafe { *predicted = 0 };
    bump(ctr::T_OPEN);
    let sw = switches();
    let none = sw & F_ON != 0 && thread == PSEUDO_THREAD && matches!(words(), Some((_, 0)));
    if !none || sw & F_VERIFY != 0 {
        // SAFETY: as above.
        unsafe { *predicted = u32::from(none) };
        bump(ctr::T_SERVER);
        return 0;
    }
    bump(ctr::T_LOCAL);
    STATUS_NO_TOKEN
}

/// ntdll, after the server answered a thread-token open [`vmm_tokopen_thread`] predicted (verify
/// mode): the server's status must be STATUS_NO_TOKEN when still no thread impersonates (a count
/// that moved meanwhile makes the comparison void); a difference bumps tokopen-vdiff and logs.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_tokopen_thread_done(predicted: u32, status: u32) {
    if predicted == 0 || !matches!(words(), Some((_, 0))) {
        return;
    }
    bump(ctr::T_VERIFIED);
    if status != STATUS_NO_TOKEN {
        bump(ctr::VDIFF);
        crate::log::line(format_args!(
            "verify NtOpenThreadTokenEx(GetCurrentThread()): predicted STATUS_NO_TOKEN, server status {status:#x}"
        ));
    }
}

/// ntdll, `NtClose(handle)` after the pseudo-handle, local-sync and recycled-event checks: 1 = the
/// handle is kept (STATUS_SUCCESS), 2 = it was closed already and is kept (STATUS_INVALID_HANDLE),
/// 0 = close it as usual.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_tokopen_close(handle: u32) -> i32 {
    if TRACKED.load(Ordering::Relaxed) == 0 || switches() & F_ON == 0 {
        return 0;
    }
    let handle = norm(handle);
    with_table(|s| {
        let Some(x) = s
            .iter_mut()
            .find(|x| x.state != State::Free && x.handle == handle)
        else {
            return 0;
        };
        if !still_ours(x) {
            free(x);
            bump(ctr::FORGOT);
            return 0;
        }
        if x.state == State::Kept {
            bump(ctr::INVALID);
            return 2;
        }
        let same = matches!(words(), Some((epoch, 0)) if epoch == x.epoch);
        // exact under the lock: every unlock stores the count
        // hidden from every request (the server's get_handle, every fast path) before the
        // program's close returns
        if same && (KEPT.load(Ordering::Relaxed) as usize) < KEEP_MAX && hide(x.handle, x.hgen) {
            x.state = State::Kept;
            bump(ctr::KEPT);
            return 1;
        }
        *x = FREE;
        0
    })
    .unwrap_or(0)
}

#[cfg(test)]
mod tests;
