// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K7b (STATE-k7.md §8): token queries answered in the process.
//!
//! Every process start asked the server 6-7 times for its user SID (`get_token_sid` on the
//! effective-token pseudo handle `-6`, for `HKCU`'s path), and programs ask for their groups,
//! privileges, elevation and default DACL the same way. A token's contents change only through
//! the server, and the server counts every change a query could see in the handle mirror's
//! header (`W_TOKEN_EPOCH`; freed tokens in `W_TOKEN_DEATHS`; impersonating threads in
//! `W_TOKEN_IMP`). So ntdll's `NtQueryInformationToken` keeps the server's answers here, per
//! token and information class, with the counters they were learnt at, and answers a query
//! whose counters have not moved without a request.
//!
//! **Keys.** The process token (`-4`, and `-6` while no thread anywhere impersonates), or a real
//! handle's token by the mirror's object id (type TOKEN, `TOKEN_QUERY` granted, as the server's
//! access check). Object-keyed entries also need `W_TOKEN_DEATHS` unchanged.
//!
//! **What is kept.** The caller-visible answer of a successful query, in canonical form (a SID,
//! groups as count + attributes + SIDs, privileges, a DACL, or the fixed-size output). It is
//! learnt from a private copy of the caller's buffer taken right after the reply (never from the
//! buffer itself, which another thread may rewrite), parsed at the fixed positions ntdll writes
//! to (pointers in it are checked, never followed). Answers are formatted exactly as ntdll
//! formats the server's reply, including `STATUS_BUFFER_TOO_SMALL` and the return length for
//! short buffers; a query whose answer would write outside the caller's buffer, or to NULL, asks
//! the server.
//!
//! **Switches.** Opt-in `VMMATE_NT_ON=token_info` (OBJ family). Verify mode
//! (`VMMATE_NT_VERIFY=NtQueryInformationToken` or `OBJ`): every known answer is formatted into a
//! shadow copy of the caller's buffer, the server is asked, and status, return length and the
//! buffer are compared (`token-vdiff`).

use super::layout;
use super::mirror;
use super::words::{self, W_TOKEN_DEATHS, W_TOKEN_EPOCH, W_TOKEN_IMP};
use crate::family::Family;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_BUFFER_TOO_SMALL: u32 = 0xC000_0023;
pub const STATUS_INVALID_HANDLE: u32 = 0xC000_0008;
const TOKEN_QUERY: u32 = 8;

/// `TOKEN_INFORMATION_CLASS` values this module answers.
pub mod class {
    pub const USER: u32 = 1;
    pub const GROUPS: u32 = 2;
    pub const PRIVILEGES: u32 = 3;
    pub const OWNER: u32 = 4;
    pub const PRIMARY_GROUP: u32 = 5;
    pub const DEFAULT_DACL: u32 = 6;
    pub const TYPE: u32 = 8;
    pub const IMPERSONATION_LEVEL: u32 = 9;
    pub const STATISTICS: u32 = 10;
    pub const SESSION_ID: u32 = 12;
    pub const ELEVATION_TYPE: u32 = 18;
    pub const ELEVATION: u32 = 20;
    pub const LOGON_SID: u32 = 28;
}

/// The fixed output size of a fixed-size class (ntdll's `info_len`), 0 for the others.
pub fn fixed_len(cls: u32) -> usize {
    match cls {
        class::TYPE
        | class::IMPERSONATION_LEVEL
        | class::SESSION_ID
        | class::ELEVATION_TYPE
        | class::ELEVATION => 4,
        class::STATISTICS => 56,
        _ => 0,
    }
}

pub fn handled(cls: u32) -> bool {
    matches!(
        cls,
        class::USER
            | class::GROUPS
            | class::PRIVILEGES
            | class::OWNER
            | class::PRIMARY_GROUP
            | class::DEFAULT_DACL
            | class::LOGON_SID
    ) || fixed_len(cls) != 0
}

/// The header of a SID-carrying class's output (`TOKEN_USER` is a `SID_AND_ATTRIBUTES`).
fn sid_header(cls: u32) -> usize {
    if cls == class::USER { 16 } else { 8 }
}

// ------------------------------------------------------------------ the caller's buffer

/// The caller's output buffer: `len` bytes at `ptr` (NULL allowed only with nothing written).
/// Pointers written into it are `base`-relative (`base` is the caller's buffer even when `ptr` is
/// a verify-mode shadow copy).
#[derive(Clone, Copy)]
pub struct Out {
    pub ptr: *mut u8,
    pub len: usize,
    pub base: u64,
}

impl Out {
    fn fits(&self, off: usize, n: usize) -> bool {
        !self.ptr.is_null() && off.checked_add(n).is_some_and(|e| e <= self.len)
    }
    /// # Safety: `fits(off, src.len())` was checked by the caller (format checks every write
    /// plan before writing anything).
    unsafe fn put(&self, off: usize, src: &[u8]) {
        // SAFETY: see above; the buffer is the caller's (or the shadow), `len` bytes long.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.add(off), src.len()) }
    }
}

fn sid_len_at(b: &[u8], off: usize) -> Option<usize> {
    let rev = *b.get(off)?;
    let n = *b.get(off + 1)? as usize;
    let l = 8 + 4 * n;
    (rev == 1 && n <= 15 && off + l <= b.len()).then_some(l)
}

/// Formats the answer `data` (canonical form, see the module docs) of class `cls` into `out`, as
/// ntdll formats the server's reply. Returns (status, return length), or None when the answer
/// would write outside the buffer (or to NULL): the server is asked then.
pub fn format(cls: u32, data: &[u8], out: &Out) -> Option<(u32, u32)> {
    match cls {
        class::USER | class::OWNER | class::PRIMARY_GROUP => {
            let h = sid_header(cls);
            let l = data.len();
            let avail = out.len.saturating_sub(h);
            let ret = (l + h) as u32;
            if out.len < h || l > avail {
                return Some((STATUS_BUFFER_TOO_SMALL, ret));
            }
            if !out.fits(0, h + l) {
                return None;
            }
            let p = out.base.wrapping_add(h as u64);
            // SAFETY: fits(0, h + l) checked above.
            unsafe {
                out.put(h, data);
                out.put(0, &p.to_le_bytes());
                if cls == class::USER {
                    out.put(8, &0u32.to_le_bytes());
                }
            }
            Some((STATUS_SUCCESS, ret))
        }
        class::GROUPS | class::LOGON_SID => {
            let count = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?) as usize;
            let attrs = data.get(4..4 + 4 * count)?;
            let sids = &data[4 + 4 * count..];
            let reply = 4 * count + sids.len();
            let needed = 8 + 16 * count + sids.len();
            if reply > out.len || needed > out.len {
                return Some((STATUS_BUFFER_TOO_SMALL, needed as u32));
            }
            if !out.fits(0, needed) {
                return None;
            }
            let sid0 = 8 + 16 * count;
            // SAFETY: fits(0, needed) checked; every write below is inside [0, needed).
            unsafe {
                out.put(0, &(count as u32).to_le_bytes());
                out.put(sid0, sids);
                let mut off = 0;
                for i in 0..count {
                    let p = out.base.wrapping_add((sid0 + off) as u64);
                    out.put(8 + 16 * i, &p.to_le_bytes());
                    out.put(8 + 16 * i + 8, &attrs[4 * i..4 * i + 4]);
                    off += sid_len_at(sids, off)?;
                }
            }
            Some((STATUS_SUCCESS, needed as u32))
        }
        class::PRIVILEGES => {
            let l = data.len();
            let ret = (4 + l) as u32;
            if out.ptr.is_null() {
                // no reply buffer: the server refuses any privilege, PrivilegeCount is not written
                return Some((
                    if l == 0 {
                        STATUS_SUCCESS
                    } else {
                        STATUS_BUFFER_TOO_SMALL
                    },
                    ret,
                ));
            }
            // ntdll writes PrivilegeCount whatever the length: ask the server for buffers under 4
            if !out.fits(0, 4) {
                return None;
            }
            let max = out.len.saturating_sub(4);
            let ok = l <= max;
            if ok && !out.fits(4, l) {
                return None;
            }
            // SAFETY: fits(0, 4) and, when ok, fits(4, l) checked.
            unsafe {
                if ok {
                    out.put(4, data);
                }
                out.put(0, &((l / 12) as u32).to_le_bytes());
            }
            Some((
                if ok {
                    STATUS_SUCCESS
                } else {
                    STATUS_BUFFER_TOO_SMALL
                },
                ret,
            ))
        }
        class::DEFAULT_DACL => {
            let l = data.len();
            let ret = (l + 8) as u32;
            let avail = out.len.saturating_sub(8);
            if l > avail {
                return Some((STATUS_BUFFER_TOO_SMALL, ret));
            }
            if !out.fits(0, 8 + l) {
                return None;
            }
            let p = if l != 0 { out.base.wrapping_add(8) } else { 0 };
            // SAFETY: fits(0, 8 + l) checked.
            unsafe {
                out.put(8, data);
                out.put(0, &p.to_le_bytes());
            }
            Some((STATUS_SUCCESS, ret))
        }
        _ => {
            let n = fixed_len(cls);
            if n == 0 || data.len() != n || !out.fits(0, n) {
                return None;
            }
            // SAFETY: fits(0, n) checked.
            unsafe { out.put(0, data) };
            Some((STATUS_SUCCESS, n as u32))
        }
    }
}

/// Learns the canonical answer of a successful query of class `cls` from the caller's buffer `b`
/// (the first bytes of it; `base` its address). Writes it into `dst` and returns its length, or
/// None when the buffer does not hold what ntdll writes on success (another thread changed it, or
/// the answer does not fit `dst`).
pub fn learn(cls: u32, b: &[u8], base: u64, dst: &mut [u8]) -> Option<usize> {
    let rd64 = |off: usize| -> Option<u64> {
        Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
    };
    let rd32 = |off: usize| -> Option<u32> {
        Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
    };
    let put = |dst: &mut [u8], src: &[u8]| -> Option<usize> {
        dst.get_mut(..src.len())?.copy_from_slice(src);
        Some(src.len())
    };
    match cls {
        class::USER | class::OWNER | class::PRIMARY_GROUP => {
            let h = sid_header(cls);
            if rd64(0)? != base.wrapping_add(h as u64) || (cls == class::USER && rd32(8)? != 0) {
                return None;
            }
            let l = sid_len_at(b, h)?;
            put(dst, &b[h..h + l])
        }
        class::GROUPS | class::LOGON_SID => {
            let count = rd32(0)? as usize;
            if count > 64 {
                return None;
            }
            let sid0 = 8 + 16 * count;
            let mut off = sid0;
            let mut n = 4;
            for i in 0..count {
                if rd64(8 + 16 * i)? != base.wrapping_add(off as u64) {
                    return None;
                }
                let attr = rd32(8 + 16 * i + 8)?;
                dst.get_mut(n..n + 4)?.copy_from_slice(&attr.to_le_bytes());
                n += 4;
                off += sid_len_at(b, off)?;
            }
            let sids = b.get(sid0..off)?;
            dst.get_mut(0..4)?
                .copy_from_slice(&(count as u32).to_le_bytes());
            dst.get_mut(n..n + sids.len())?.copy_from_slice(sids);
            Some(n + sids.len())
        }
        class::PRIVILEGES => {
            let l = rd32(0)? as usize * 12;
            put(dst, b.get(4..4 + l)?)
        }
        class::DEFAULT_DACL => {
            let p = rd64(0)?;
            if p == 0 {
                return Some(0);
            }
            if p != base.wrapping_add(8) {
                return None;
            }
            let size = u16::from_le_bytes(b.get(10..12)?.try_into().ok()?) as usize;
            if size < 8 {
                return None;
            }
            put(dst, b.get(8..8 + size)?)
        }
        _ => {
            let n = fixed_len(cls);
            if n == 0 {
                return None;
            }
            put(dst, b.get(..n)?)
        }
    }
}

// ------------------------------------------------------------------ the cache

pub const DATA: usize = 1024;
const ENTRIES: usize = 32;
/// The key of the process's own token (`-4`, and `-6` without impersonation).
pub const KEY_PROC: u64 = u64::MAX;
const PSEUDO_PROCESS: u32 = 0xffff_fffc;
const PSEUDO_EFFECTIVE: u32 = 0xffff_fffa;

#[derive(Clone, Copy)]
struct Entry {
    key: u64,
    cls: u32,
    len: u32,
    epoch: u64,
    deaths: u64,
    data: [u8; DATA],
}

const EMPTY: Entry = Entry {
    key: 0,
    cls: 0,
    len: 0,
    epoch: 0,
    deaths: 0,
    data: [0; DATA],
};

struct Cache {
    lock: AtomicBool,
    next: UnsafeCell<usize>,
    e: UnsafeCell<[Entry; ENTRIES]>,
}

// SAFETY: `next` and `e` are only touched while `lock` is held.
unsafe impl Sync for Cache {}

static CACHE: Cache = Cache {
    lock: AtomicBool::new(false),
    next: UnsafeCell::new(0),
    e: UnsafeCell::new([EMPTY; ENTRIES]),
};

/// Runs `f` on the entries under the lock; None when another thread holds it (a thread
/// suspended while holding it never blocks the others: they ask the server).
fn with_cache<R>(f: impl FnOnce(&mut [Entry; ENTRIES], &mut usize) -> R) -> Option<R> {
    // kill-safe: a thread ended inside would turn the cache off for the process's life
    let _held = crate::sync::signals::Held::new();
    if CACHE
        .lock
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return None;
    }
    // SAFETY: the lock is held.
    let r = unsafe { f(&mut *CACHE.e.get(), &mut *CACHE.next.get()) };
    CACHE.lock.store(false, Ordering::Release);
    Some(r)
}

/// Looks up (key, cls) learnt at `epoch` (and `deaths` for object keys); copies its data.
///
/// The handle generation (`hgen`) is deliberately not part of an entry: entries are per token
/// (the server's object address), not per handle, so every handle to one token shares them, and a
/// handle closed and reused for another token yields that token's own key from the mirror. What
/// could alias is the key itself (a freed token's address reused by a new token), and every free
/// bumps `W_TOKEN_DEATHS`, which object keys must match. `hgen` is compared only across one query
/// ([`vmm_tok_done`]: the handle still names the token the ticket saw).
fn lookup(key: u64, cls: u32, epoch: u64, deaths: u64, dst: &mut [u8; DATA]) -> Option<usize> {
    with_cache(|e, _| {
        let x = e.iter().find(|x| {
            x.cls == cls
                && x.key == key
                && x.epoch == epoch
                && (key == KEY_PROC || x.deaths == deaths)
        })?;
        let n = x.len as usize;
        dst[..n].copy_from_slice(&x.data[..n]);
        Some(n)
    })?
}

fn store(key: u64, cls: u32, epoch: u64, deaths: u64, data: &[u8]) {
    with_cache(|e, next| {
        let i = e
            .iter()
            .position(|x| x.cls == cls && x.key == key)
            .unwrap_or_else(|| {
                let i = *next % ENTRIES;
                *next = i + 1;
                i
            });
        let x = &mut e[i];
        x.key = key;
        x.cls = cls;
        x.epoch = epoch;
        x.deaths = deaths;
        x.len = data.len() as u32;
        x.data[..data.len()].copy_from_slice(data);
    });
}

#[cfg(test)]
pub fn reset_for_tests() {
    with_cache(|e, n| {
        *e = [EMPTY; ENTRIES];
        *n = 0;
    });
}

// ------------------------------------------------------------------ switches and counters

pub const F_ON: u32 = 1;
pub const F_VERIFY: u32 = 2;
/// TOK1's switch alone: only TokenUser (immutable for a token's life) is answered here.
pub const F_USER: u32 = 4;
const DECIDED: u32 = 0x8000_0000;
static SWITCHES: AtomicU32 = AtomicU32::new(0);

pub mod ctr {
    pub const LOCAL: usize = 0;
    pub const SERVER: usize = 1;
    pub const LEARNT: usize = 2;
    pub const VERIFIED: usize = 3;
    pub const VDIFF: usize = 4;
    pub const N: usize = 5;
    pub const NAMES: [&str; N] = [
        "token-local",
        "token-server",
        "token-learnt",
        "token-verified",
        "token-vdiff",
    ];
}
static COUNTERS: [AtomicU64; ctr::N] = [const { AtomicU64::new(0) }; ctr::N];

fn bump(which: usize) {
    COUNTERS[which].fetch_add(1, Ordering::Relaxed);
}

pub fn counter(which: usize) -> u64 {
    COUNTERS[which].load(Ordering::Relaxed)
}

/// The switches from the configuration (pure; tested).
pub fn decide(cfg: &crate::config::Config) -> u32 {
    // TOK1: VMMATE_TOKEN_FAST=1 switches the query cache on for TokenUser with the kept opens
    // (super::tokopen); VMMATE_NT_ON=token_info answers every class
    let all = cfg.opted_in(b"token_info", Family::Obj);
    let user = cfg.token_fast && cfg.routes_to_rust(b"token_info", Family::Obj);
    if !all && !user {
        return 0;
    }
    F_ON | if all { 0 } else { F_USER }
        | if cfg.token_verify || cfg.verifies(b"NtQueryInformationToken", Family::Obj) {
            F_VERIFY
        } else {
            0
        }
}

#[cfg(test)]
pub fn set_switches_for_tests(s: u32) {
    SWITCHES.store(s | DECIDED, Ordering::Relaxed);
}

fn switches() -> u32 {
    let s = SWITCHES.load(Ordering::Relaxed);
    if s & DECIDED != 0 {
        return s & !DECIDED;
    }
    let s = decide(crate::config());
    SWITCHES.store(s | DECIDED, Ordering::Relaxed);
    s
}

// ------------------------------------------------------------------ tickets

/// What a query saw before its request (ntdll keeps it on its stack: `struct vmm_tok_ticket`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ticket {
    pub key: u64,
    pub epoch: u64,
    pub deaths: u64,
    pub handle: u32,
    pub hgen: u32,
    /// T_* below
    pub flags: u32,
    /// the status of an answered query
    pub status: u32,
    /// verify mode: the predicted status and return length
    pub pstatus: u32,
    pub pretlen: u32,
}

pub const T_LEARN: u32 = 1;
pub const T_VERIFY: u32 = 2;
pub const T_PREDICTED: u32 = 4;

/// The server's token words (crate::obj::words, read-only here): (epoch, deaths, impersonating
/// threads), read consistently (the epoch is the same before and after), or None (no mirror, no
/// words object, an old server).
pub(super) fn words() -> Option<(u64, u64, u32)> {
    if super::features() & super::OBJ_MIRROR == 0
        || mirror::features() & layout::FEAT_TOKEN_EPOCH == 0
    {
        return None;
    }
    let v = words::view()?;
    let (e, d, i) = (
        v.a64(W_TOKEN_EPOCH)?,
        v.a64(W_TOKEN_DEATHS)?,
        v.a32(W_TOKEN_IMP)?,
    );
    for _ in 0..4 {
        let e0 = e.load(Ordering::Acquire);
        let dd = d.load(Ordering::Acquire);
        let ii = i.load(Ordering::Acquire);
        if e.load(Ordering::Acquire) == e0 {
            return Some((e0, dd, ii));
        }
    }
    None
}

/// The key of `handle` now: (key, generation), or None (ask the server, learn nothing).
fn key_of(handle: u32, imp: u32) -> Option<(u64, u32)> {
    match handle {
        PSEUDO_PROCESS => Some((KEY_PROC, 0)),
        PSEUDO_EFFECTIVE if imp == 0 => Some((KEY_PROC, 0)),
        _ => {
            let e = super::live(handle)?;
            (e.live() && e.ty == layout::ty::TOKEN && e.access & TOKEN_QUERY != 0 && e.obj != 0)
                .then_some((e.obj, e.hgen))
        }
    }
}

/// Fills `t` for a query of `cls` on `handle`, and the cached answer into `dst` if there is one.
fn ticket(handle: u32, cls: u32, t: &mut Ticket, dst: &mut [u8; DATA]) -> Option<usize> {
    let (epoch, deaths, imp) = words()?;
    let (key, hgen) = key_of(handle, imp)?;
    *t = Ticket {
        key,
        epoch,
        deaths,
        handle,
        hgen,
        flags: T_LEARN,
        ..Ticket::default()
    };
    lookup(key, cls, epoch, deaths, dst)
}

// ------------------------------------------------------------------ FFI for ntdll

/// ntdll, `NtQueryInformationToken` after its fixed-length check. Returns 1 when answered here
/// (`t.status`, `*retlen` set, the buffer written), else 0 and `t` filled for
/// [`vmm_tok_done`] (and [`vmm_tok_predict`] when `t.flags` has `T_VERIFY`). `retlen` may be
/// NULL.
///
/// # Safety
/// `info` is the caller's buffer of `length` bytes (or NULL), `retlen` NULL or writable, `t`
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tok_query(
    handle: u32,
    cls: u32,
    info: *mut u8,
    length: u32,
    retlen: *mut u32,
    t: *mut Ticket,
) -> i32 {
    // SAFETY: t is writable (caller).
    let t = unsafe { &mut *t };
    *t = Ticket::default();
    // TOK1: a handle the program closed and super::tokopen keeps is invalid to the program
    if super::tokopen::kept(handle) {
        t.status = STATUS_INVALID_HANDLE;
        return 1;
    }
    let sw = switches();
    if sw & F_ON == 0 || !handled(cls) || (sw & F_USER != 0 && cls != class::USER) {
        return 0;
    }
    let mut d = [0u8; DATA];
    let hit = ticket(handle, cls, t, &mut d);
    if t.flags == 0 {
        return 0;
    }
    if sw & F_VERIFY != 0 {
        t.flags |= T_VERIFY;
        bump(ctr::SERVER);
        return 0;
    }
    let out = Out {
        ptr: info,
        len: length as usize,
        base: info as u64,
    };
    let Some((status, ret)) = hit.and_then(|n| format(cls, &d[..n], &out)) else {
        bump(ctr::SERVER);
        return 0;
    };
    if !retlen.is_null() {
        // SAFETY: retlen is writable (caller).
        unsafe { *retlen = ret };
    }
    t.status = status;
    bump(ctr::LOCAL);
    1
}

/// ntdll, verify mode, before the request: formats the cached answer (if any) into `shadow`, a
/// copy of the caller's `length`-byte buffer, with pointers relative to `info`.
///
/// # Safety
/// `shadow` holds `length` writable bytes (or is NULL with `info` NULL); `t` came from
/// [`vmm_tok_query`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tok_predict(
    t: *mut Ticket,
    cls: u32,
    shadow: *mut u8,
    length: u32,
    info: *const u8,
) {
    // SAFETY: t is writable (caller).
    let t = unsafe { &mut *t };
    if t.flags & T_VERIFY == 0 {
        return;
    }
    let mut d = [0u8; DATA];
    let Some(n) = lookup(t.key, cls, t.epoch, t.deaths, &mut d) else {
        return;
    };
    let out = Out {
        ptr: if info.is_null() {
            core::ptr::null_mut()
        } else {
            shadow
        },
        len: length as usize,
        base: info as u64,
    };
    if let Some((s, r)) = format(cls, &d[..n], &out) {
        t.pstatus = s;
        t.pretlen = r;
        t.flags |= T_PREDICTED;
    }
}

/// ntdll, after the server answered (`status`, the return length `ret` if `has_ret`): compares a
/// verify-mode prediction, and learns a successful answer if nothing changed meanwhile.
///
/// # Safety
/// As [`vmm_tok_predict`]; `info` holds the `length` bytes the server's answer was written to.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tok_done(
    t: *const Ticket,
    cls: u32,
    status: u32,
    info: *const u8,
    length: u32,
    ret: u32,
    has_ret: i32,
    shadow: *const u8,
) {
    // SAFETY: t is readable (caller).
    let t = unsafe { &*t };
    if t.flags == 0 {
        return;
    }
    // Only the bytes the answer occupies are read: a caller may claim a longer buffer than it has
    // (Wine never touches the rest), so nothing past the return length is read.
    // (a fixed-size class writes exactly its size; the others say how much in the return length)
    let fixed = fixed_len(cls);
    let len = if fixed != 0 {
        (length as usize).min(fixed)
    } else if has_ret != 0 {
        (length as usize).min(ret.max(t.pretlen) as usize)
    } else {
        length as usize
    };
    if t.flags & T_PREDICTED != 0 {
        bump(ctr::VERIFIED);
        let same_bytes = info.is_null()
            || shadow.is_null()
            // SAFETY: both hold `length` readable bytes (caller).
            || unsafe {
                core::slice::from_raw_parts(info, len) == core::slice::from_raw_parts(shadow, len)
            };
        let same = t.pstatus == status && (has_ret == 0 || t.pretlen == ret) && same_bytes;
        if !same {
            bump(ctr::VDIFF);
            crate::log::line(format_args!(
                "verify token class {cls} handle {:#x}: predicted {:#x} len {} bytes, server {:#x} len {} (bytes {})",
                t.handle,
                t.pstatus,
                t.pretlen,
                status,
                ret,
                if same_bytes { "same" } else { "differ" }
            ));
        }
    }
    // learnt only when the size of what the server wrote is known
    if status != STATUS_SUCCESS
        || t.flags & T_LEARN == 0
        || info.is_null()
        || (fixed == 0 && has_ret == 0)
    {
        return;
    }
    let len = if fixed != 0 {
        len
    } else {
        len.min(ret as usize)
    };
    // A private copy of the reply first: another thread of the program may rewrite its buffer at
    // any time, so everything below (validation and the cached answer) uses only the copy.
    let mut b = [0u8; SNAP];
    // SAFETY: info holds `length` >= `len` readable bytes (caller).
    let n = unsafe { snapshot(info, len, &mut b) };
    // nothing a query could see changed, and the handle still names the same token
    let unchanged = || {
        let Some((epoch, deaths, imp)) = words() else {
            return false;
        };
        if epoch != t.epoch || (t.key != KEY_PROC && deaths != t.deaths) {
            return false;
        }
        matches!(key_of(t.handle, imp), Some((k, g)) if k == t.key && g == t.hgen)
    };
    if let Some((d, l)) = learn_from(cls, &b[..n], info as u64, unchanged) {
        store(t.key, cls, t.epoch, t.deaths, &d[..l]);
        bump(ctr::LEARNT);
    }
}

/// The size of the private copy of a reply.
const SNAP: usize = 2 * DATA;

/// Copies the first `len` bytes (at most [`SNAP`]) of the reply at `info` into `b`; returns how
/// many.
///
/// # Safety
/// `info` holds at least `len` readable bytes.
unsafe fn snapshot(info: *const u8, len: usize, b: &mut [u8; SNAP]) -> usize {
    let n = len.min(SNAP);
    // SAFETY: caller. Only a write that lands between ntdll's reply and this copy can still
    // reach the cache; that is the program writing its own answer buffer during its own call,
    // and `learn` checks the copy's layout (pointers, lengths) as it would any reply.
    b[..n].copy_from_slice(unsafe { core::slice::from_raw_parts(info, n) });
    n
}

/// Learns the answer of class `cls` from `snap`, a private copy of the reply written at `base`,
/// when `unchanged()` (checked after the copy) says nothing a query could see moved.
fn learn_from(
    cls: u32,
    snap: &[u8],
    base: u64,
    unchanged: impl FnOnce() -> bool,
) -> Option<([u8; DATA], usize)> {
    if !unchanged() {
        return None;
    }
    let mut d = [0u8; DATA];
    let l = learn(cls, snap, base, &mut d)?;
    Some((d, l))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID_USER: [u8; 28] = [
        1, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xe8, 3, 0, 0,
    ];
    const SID_WORLD: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];

    fn run(cls: u32, data: &[u8], len: usize, null: bool) -> (Option<(u32, u32)>, Vec<u8>) {
        let mut buf = vec![0xccu8; len.max(1)];
        let out = Out {
            ptr: if null {
                core::ptr::null_mut()
            } else {
                buf.as_mut_ptr()
            },
            len,
            base: 0x1000,
        };
        let r = format(cls, data, &out);
        buf.truncate(len);
        (r, buf)
    }

    #[test]
    fn user_sid_by_buffer_size() {
        let (r, b) = run(class::USER, &SID_USER, 0, true);
        assert_eq!(r, Some((STATUS_BUFFER_TOO_SMALL, 44)));
        assert!(b.is_empty());
        let (r, b) = run(class::USER, &SID_USER, 43, false);
        assert_eq!(r, Some((STATUS_BUFFER_TOO_SMALL, 44)));
        assert!(
            b.iter().all(|&x| x == 0xcc),
            "nothing written when too small"
        );
        let (r, b) = run(class::USER, &SID_USER, 60, false);
        assert_eq!(r, Some((STATUS_SUCCESS, 44)));
        assert_eq!(&b[0..8], &0x1010u64.to_le_bytes());
        assert_eq!(&b[8..12], &[0, 0, 0, 0]);
        assert_eq!(&b[12..16], &[0xcc; 4], "padding untouched");
        assert_eq!(&b[16..44], &SID_USER);
        assert!(b[44..].iter().all(|&x| x == 0xcc));
        let mut d = [0u8; DATA];
        assert_eq!(learn(class::USER, &b, 0x1000, &mut d), Some(28));
        assert_eq!(&d[..28], &SID_USER);
        // a buffer another thread changed is not learnt
        let mut bad = b.clone();
        bad[0] ^= 8;
        assert_eq!(learn(class::USER, &bad, 0x1000, &mut d), None);
    }

    #[test]
    fn owner_and_primary_group_have_an_8_byte_header() {
        let (r, b) = run(class::OWNER, &SID_WORLD, 20, false);
        assert_eq!(r, Some((STATUS_SUCCESS, 20)));
        assert_eq!(&b[0..8], &0x1008u64.to_le_bytes());
        assert_eq!(&b[8..20], &SID_WORLD);
        let (r, _) = run(class::PRIMARY_GROUP, &SID_WORLD, 19, false);
        assert_eq!(r, Some((STATUS_BUFFER_TOO_SMALL, 20)));
        // a NULL buffer that claims a length asks the server
        assert_eq!(run(class::OWNER, &SID_WORLD, 20, true).0, None);
    }

    fn groups_data() -> Vec<u8> {
        let mut d = 2u32.to_le_bytes().to_vec();
        d.extend_from_slice(&7u32.to_le_bytes());
        d.extend_from_slice(&0xc000_0007u32.to_le_bytes());
        d.extend_from_slice(&SID_WORLD);
        d.extend_from_slice(&SID_USER);
        d
    }

    #[test]
    fn groups_round_trip_and_sizes() {
        let d = groups_data();
        let needed = 8 + 32 + 12 + 28;
        // the server's reply (attrs + SIDs = 48 bytes) fits but the output does not
        let (r, b) = run(class::GROUPS, &d, 60, false);
        assert_eq!(r, Some((STATUS_BUFFER_TOO_SMALL, needed as u32)));
        assert!(b.iter().all(|&x| x == 0xcc));
        let (r, _) = run(class::GROUPS, &d, 0, true);
        assert_eq!(r, Some((STATUS_BUFFER_TOO_SMALL, needed as u32)));
        let (r, b) = run(class::GROUPS, &d, 100, false);
        assert_eq!(r, Some((STATUS_SUCCESS, needed as u32)));
        assert_eq!(&b[0..4], &2u32.to_le_bytes());
        assert_eq!(&b[4..8], &[0xcc; 4]);
        assert_eq!(&b[8..16], &(0x1000u64 + 40).to_le_bytes());
        assert_eq!(&b[16..20], &7u32.to_le_bytes());
        assert_eq!(&b[24..32], &(0x1000u64 + 52).to_le_bytes());
        assert_eq!(&b[32..36], &0xc000_0007u32.to_le_bytes());
        let mut l = [0u8; DATA];
        assert_eq!(learn(class::GROUPS, &b, 0x1000, &mut l), Some(d.len()));
        assert_eq!(&l[..d.len()], &d[..]);
        // no groups
        let (r, b) = run(class::LOGON_SID, &0u32.to_le_bytes(), 8, false);
        assert_eq!(r, Some((STATUS_SUCCESS, 8)));
        assert_eq!(&b[0..4], &[0; 4]);
    }

    #[test]
    fn privileges_count_is_written_even_when_too_small() {
        let mut d = Vec::new();
        for i in 0..3u32 {
            d.extend_from_slice(&(i + 2).to_le_bytes());
            d.extend_from_slice(&0u32.to_le_bytes());
            d.extend_from_slice(&(i & 1).to_le_bytes());
        }
        let (r, b) = run(class::PRIVILEGES, &d, 16, false);
        assert_eq!(r, Some((STATUS_BUFFER_TOO_SMALL, 40)));
        assert_eq!(&b[0..4], &3u32.to_le_bytes());
        assert!(b[4..].iter().all(|&x| x == 0xcc));
        assert_eq!(
            run(class::PRIVILEGES, &d, 0, true).0,
            Some((STATUS_BUFFER_TOO_SMALL, 40))
        );
        assert_eq!(run(class::PRIVILEGES, &d, 3, false).0, None);
        let (r, b) = run(class::PRIVILEGES, &d, 40, false);
        assert_eq!(r, Some((STATUS_SUCCESS, 40)));
        let mut l = [0u8; DATA];
        assert_eq!(learn(class::PRIVILEGES, &b, 0x1000, &mut l), Some(36));
        assert_eq!(&l[..36], &d[..]);
    }

    #[test]
    fn default_dacl_present_and_absent() {
        let mut acl = vec![2u8, 0, 28, 0, 1, 0, 0, 0];
        acl.extend_from_slice(&[0, 0, 20, 0, 0, 0, 0, 0x10]);
        acl.extend_from_slice(&SID_WORLD);
        let (r, b) = run(class::DEFAULT_DACL, &acl, 36, false);
        assert_eq!(r, Some((STATUS_SUCCESS, 36)));
        assert_eq!(&b[0..8], &0x1008u64.to_le_bytes());
        let mut l = [0u8; DATA];
        assert_eq!(learn(class::DEFAULT_DACL, &b, 0x1000, &mut l), Some(28));
        assert_eq!(
            run(class::DEFAULT_DACL, &acl, 35, false).0,
            Some((STATUS_BUFFER_TOO_SMALL, 36))
        );
        let (r, b) = run(class::DEFAULT_DACL, &[], 8, false);
        assert_eq!(r, Some((STATUS_SUCCESS, 8)));
        assert_eq!(&b[0..8], &[0; 8]);
        assert_eq!(learn(class::DEFAULT_DACL, &b, 0x1000, &mut l), Some(0));
        assert_eq!(run(class::DEFAULT_DACL, &[], 4, false).0, None);
    }

    #[test]
    fn fixed_classes_copy_their_output() {
        let (r, b) = run(class::ELEVATION_TYPE, &3u32.to_le_bytes(), 4, false);
        assert_eq!(r, Some((STATUS_SUCCESS, 4)));
        assert_eq!(&b[..], &3u32.to_le_bytes());
        let stats = [7u8; 56];
        assert_eq!(
            run(class::STATISTICS, &stats, 64, false).0,
            Some((STATUS_SUCCESS, 56))
        );
        assert!(!handled(25), "TokenIntegrityLevel is ntdll's own");
        assert!(!handled(19), "TokenLinkedToken makes a handle");
    }

    #[test]
    fn switches_are_opt_in_with_verify() {
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            crate::config::Config::from_env(&|k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.as_bytes())
            })
        };
        assert_eq!(
            decide(&cfg(&[])),
            F_ON | F_USER,
            "TOK1's default: TokenUser only"
        );
        assert_eq!(decide(&cfg(&[("VMMATE_TOKEN_FAST", "0")])), 0);
        assert_eq!(decide(&cfg(&[("VMMATE_NT_ON", "token_info")])), F_ON);
        assert_eq!(
            decide(&cfg(&[
                ("VMMATE_NT_ON", "token_info"),
                ("VMMATE_NT_VERIFY", "NtQueryInformationToken")
            ])),
            F_ON | F_VERIFY
        );
        assert_eq!(
            decide(&cfg(&[
                ("VMMATE_NT_ON", "token_info"),
                ("VMMATE_NT_OBJ", "0")
            ])),
            0
        );
    }

    #[test]
    fn learns_from_the_private_copy_not_the_live_buffer() {
        // The server's USER reply at base 0x1000: pointer, attributes 0, the SID.
        let mut live = vec![0u8; 16 + SID_USER.len()];
        live[..8].copy_from_slice(&0x1010u64.to_le_bytes());
        live[16..].copy_from_slice(&SID_USER);
        let mut b = [0u8; SNAP];
        // SAFETY: `live` holds its length.
        let n = unsafe { snapshot(live.as_ptr(), live.len(), &mut b) };
        assert_eq!(n, live.len());
        // an app thread plants another SID in its buffer while the counters are checked
        let r = learn_from(class::USER, &b[..n], 0x1000, || {
            live[16..16 + SID_WORLD.len()].copy_from_slice(&SID_WORLD);
            live[9] = 0xff;
            true
        });
        let (d, l) = r.expect("learnt");
        assert_eq!(
            &d[..l],
            &SID_USER,
            "the server's answer, not the planted one"
        );
        assert_ne!(&live[16..28], &SID_USER[..12]);
        // a counter that moved learns nothing
        assert!(learn_from(class::USER, &b[..n], 0x1000, || false).is_none());
        // the copy is bounded by the reply's length and by SNAP
        let big = vec![7u8; SNAP + 100];
        // SAFETY: `big` holds its length.
        assert_eq!(unsafe { snapshot(big.as_ptr(), 10, &mut b) }, 10);
        // SAFETY: as above.
        assert_eq!(unsafe { snapshot(big.as_ptr(), big.len(), &mut b) }, SNAP);
    }

    #[test]
    fn mirror_refuses_token_counters_once_a_thread_impersonates() {
        use super::super::writer::token_features;
        let f = layout::FEAT_PUSH_FD | layout::FEAT_TOKEN_EPOCH;
        assert_eq!(token_features(f, 0), f);
        assert_eq!(token_features(f, 1), layout::FEAT_PUSH_FD);
        assert_eq!(token_features(f, u32::MAX), layout::FEAT_PUSH_FD);
    }

    #[test]
    fn cache_keys_epochs_and_deaths() {
        let _g = super::super::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        let mut d = [0u8; DATA];
        store(KEY_PROC, class::USER, 5, 1, &SID_USER);
        assert_eq!(lookup(KEY_PROC, class::USER, 5, 1, &mut d), Some(28));
        assert_eq!(
            lookup(KEY_PROC, class::USER, 6, 1, &mut d),
            None,
            "epoch moved"
        );
        assert_eq!(
            lookup(KEY_PROC, class::USER, 5, 9, &mut d),
            Some(28),
            "deaths do not matter for the process token"
        );
        assert_eq!(lookup(KEY_PROC, class::OWNER, 5, 1, &mut d), None);
        store(0xabc, class::USER, 5, 1, &SID_WORLD);
        assert_eq!(lookup(0xabc, class::USER, 5, 1, &mut d), Some(12));
        assert_eq!(
            lookup(0xabc, class::USER, 5, 2, &mut d),
            None,
            "a token died"
        );
        // relearning replaces in place
        store(KEY_PROC, class::USER, 6, 1, &SID_WORLD);
        assert_eq!(lookup(KEY_PROC, class::USER, 6, 1, &mut d), Some(12));
        for k in 0..64u64 {
            store(k + 1, class::TYPE, 1, 1, &[1, 0, 0, 0]);
        }
        reset_for_tests();
    }
}
