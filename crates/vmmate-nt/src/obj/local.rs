// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Process-local handles (docs/designs/k2-handles.md §2.7): handles of objects that live only in
//! this process (K3's unnamed events, semaphores, mutants and timers today). The values are K3's
//! range, `HBASE + 4 * (n + 1)` for slot n < 2^20 (the low two tag bits are ignored, as on
//! Windows); the server never sees them unless the object is promoted (K3 owns promotion, per
//! object).
//!
//! A slot is three words (24 bytes, atomics; chunks of 8,192 mapped on first use, no malloc):
//! - `w0 = gen:32 | state:8` (state FREE, BUSY while an insert fills the slot, LIVE). `gen` changes
//!   when a handle is removed, so every lifetime of a value has its own generation;
//! - `w1 = access:32 | attrs:8 | kind:8` (attrs: inherit 1, protect-from-close 2, as
//!   `HANDLE_FLAG_*`);
//! - `w2 = object:32 | reserved:32` (the owner's object index).
//!
//! Freed values go to a lock-free FIFO queue and are handed out again in the order they were freed,
//! only once at least [`REUSE_DISTANCE`] (64) other values were freed after them; until then new
//! values come from the never-used ones. `DUPLICATE_CLOSE_SOURCE` in the process keeps the source's
//! value ([`retarget`]).
//!
//! Every operation is lock-free (CAS on `w0`): one winner per insert into a free slot and per
//! remove of a live generation. A remove invalidates the generation before it returns the object,
//! so a waiter that looked a handle up and then took a reference under its owner's lock checks
//! [`still`] and retries on a mismatch (the remove-vs-wait race). The reference count per object
//! is the owner's (K3's record): `insert` and `remove` hand the object index back and forth.
//!
//! Off with `VMMATE_NT_OFF=local_handles` (`enabled()` false: the owner keeps its own handles).

use core::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// First value is `HBASE + 4` (K3's interim range, kept).
pub const HBASE: u32 = 0x2000_0000;
/// Slots (20-bit index).
pub const MAX: usize = 1 << 20;
// the same range as K3's interim table, which this one replaces
const _: () = assert!(HBASE as u64 == crate::sync::HBASE && MAX == crate::sync::MAX_HANDLES);
const CHUNK: usize = 8192;
const CHUNKS: usize = MAX / CHUNK;

pub const ATTR_INHERIT: u8 = 1;
pub const ATTR_PROTECT: u8 = 2;

const ST_FREE: u8 = 0;
const ST_BUSY: u8 = 1;
const ST_LIVE: u8 = 2;

pub const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;
pub const STATUS_HANDLE_NOT_CLOSABLE: u32 = 0xc000_0235;

#[repr(C)]
struct Slot {
    w0: AtomicU64,
    w1: AtomicU64,
    w2: AtomicU64,
}

static CHUNK_PTR: [AtomicPtr<Slot>; CHUNKS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; CHUNKS];
/// Slots ever handed out (values above it were never used).
static TOP: AtomicU32 = AtomicU32::new(0);
/// A freed value is handed out again only after at least this many others were freed after it:
/// Wine's thread pool closes a waited duplicate and duplicates again, and a value handed straight
/// back lets a stale wait snapshot take the new duplicate's signal (K3, test_RtlRegisterWait).
pub const REUSE_DISTANCE: u64 = 64;
/// 0 undecided, 1 on, 2 off.
static ENABLED: AtomicU8 = AtomicU8::new(0);

/// Whether the table is on (the routing switches: `VMMATE_NT_OBJ=0`, `VMMATE_NT_OFF=local_handles`).
pub fn enabled() -> bool {
    match ENABLED.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::config().routes_to_rust(b"local_handles", crate::family::Family::Obj);
            ENABLED.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

#[inline]
const fn w0(hgen: u32, st: u8) -> u64 {
    (hgen as u64) << 32 | st as u64
}

#[inline]
fn gen_of(w: u64) -> u32 {
    (w >> 32) as u32
}

#[inline]
fn st_of(w: u64) -> u8 {
    w as u8
}

#[inline]
const fn w1(access: u32, attrs: u8, kind: u8) -> u64 {
    (access as u64) << 32 | (attrs as u64) << 8 | kind as u64
}

/// Whether `handle` is in the local range (tag bits ignored).
#[inline]
pub fn is_local(handle: u64) -> bool {
    handle.wrapping_sub(HBASE as u64 + 4) < (MAX as u64) << 2
}

#[inline]
fn slot_index(handle: u64) -> Option<usize> {
    is_local(handle).then(|| ((handle - HBASE as u64 - 4) >> 2) as usize)
}

/// The handle value of slot `n`.
#[inline]
pub fn handle_of(n: usize) -> u32 {
    HBASE + 4 * (n as u32 + 1)
}

fn slot(n: usize, create: bool) -> Option<&'static Slot> {
    if n >= MAX {
        return None;
    }
    let (c, i) = (n / CHUNK, n % CHUNK);
    let mut p = CHUNK_PTR[c].load(Ordering::Acquire);
    if p.is_null() {
        if !create {
            return None;
        }
        // SAFETY: anonymous zeroed memory, never unmapped once published.
        let m = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                CHUNK * core::mem::size_of::<Slot>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if m == libc::MAP_FAILED {
            return None;
        }
        match CHUNK_PTR[c].compare_exchange(
            core::ptr::null_mut(),
            m.cast(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => p = m.cast(),
            Err(other) => {
                // SAFETY: our own mapping, never published.
                unsafe { libc::munmap(m, CHUNK * core::mem::size_of::<Slot>()) };
                p = other;
            }
        }
    }
    // SAFETY: a published chunk of CHUNK slots.
    Some(unsafe { &*p.add(i) })
}

/// A live local handle, read consistently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalRef {
    pub object: u32,
    pub access: u32,
    pub attrs: u8,
    pub kind: u8,
    pub hgen: u32,
}

/// A handle at a given value (`handle`, which must never have been handed out in this process): an
/// inherited local value whose object the parent promoted (K3, `sync::inherited`). Values below it that
/// were never used stay unused. False when the value is taken or out of range.
pub fn insert_at(handle: u64, object: u32, access: u32, attrs: u8, kind: u8) -> bool {
    let Some(n) = slot_index(handle) else {
        return false;
    };
    let Some(s) = slot(n, true) else {
        return false;
    };
    // fresh values start above it from now on
    let mut top = TOP.load(Ordering::Relaxed);
    while (top as usize) <= n {
        match TOP.compare_exchange_weak(top, n as u32 + 1, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => break,
            Err(t) => top = t,
        }
    }
    let cur = s.w0.load(Ordering::Acquire);
    if st_of(cur) != ST_FREE
        || s.w0
            .compare_exchange(
                cur,
                w0(gen_of(cur), ST_BUSY),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
    {
        return false;
    }
    s.w1.store(w1(access, attrs, kind), Ordering::Relaxed);
    s.w2.store(object as u64, Ordering::Relaxed);
    s.w0.store(w0(gen_of(cur), ST_LIVE), Ordering::Release);
    true
}

/// A new handle for `object`. Values come from the free queue in the order they were freed, once
/// at least [`REUSE_DISTANCE`] others were freed after them; otherwise a never-used value. None:
/// the table is full.
pub fn insert(object: u32, access: u32, attrs: u8, kind: u8) -> Option<u32> {
    loop {
        let n = match free_pop(REUSE_DISTANCE) {
            Some(n) => n,
            None => {
                let top = TOP.fetch_add(1, Ordering::Relaxed) as usize;
                if top < MAX {
                    top
                } else {
                    TOP.fetch_sub(1, Ordering::Relaxed);
                    // full: any freed value, whatever its distance
                    free_pop(0)?
                }
            }
        };
        let s = slot(n, true)?;
        let cur = s.w0.load(Ordering::Acquire);
        if st_of(cur) == ST_FREE
            && s.w0
                .compare_exchange(
                    cur,
                    w0(gen_of(cur), ST_BUSY),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            s.w1.store(w1(access, attrs, kind), Ordering::Relaxed);
            s.w2.store(object as u64, Ordering::Relaxed);
            s.w0.store(w0(gen_of(cur), ST_LIVE), Ordering::Release);
            return Some(handle_of(n));
        }
        // a value handed out twice cannot happen (each freed value is queued once); retry
    }
}

/// `DUPLICATE_CLOSE_SOURCE` of a local handle into this process: the source's value stays, with the
/// new access and attributes (the object and the generation stay). None: not a live local handle.
pub fn retarget(handle: u64, access: u32, attrs: u8) -> Option<LocalRef> {
    let s = slot(slot_index(handle)?, false)?;
    loop {
        let a = s.w0.load(Ordering::Acquire);
        if st_of(a) != ST_LIVE {
            return None;
        }
        let b = s.w1.load(Ordering::Acquire);
        let new = w1(access, attrs, b as u8);
        if s.w1
            .compare_exchange(b, new, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if s.w0.load(Ordering::Acquire) == a {
                return lookup(handle);
            }
            let _ =
                s.w1.compare_exchange(new, b, Ordering::AcqRel, Ordering::Relaxed);
            return None;
        }
    }
}

// ---- the free queue: a bounded lock-free FIFO of freed slot numbers (one cell per slot, so it
// never overflows; each freed value is queued once). Cell word = turn:32 | value:32; the cell for
// position p is p % MAX, and round r = p / MAX enqueues at turn 2r and dequeues at turn 2r + 1,
// so the zeroed mapping is a valid empty queue.

static QUEUE: AtomicPtr<AtomicU64> = AtomicPtr::new(core::ptr::null_mut());
static Q_HEAD: AtomicU64 = AtomicU64::new(0);
static Q_TAIL: AtomicU64 = AtomicU64::new(0);

fn queue() -> Option<&'static [AtomicU64]> {
    let mut p = QUEUE.load(Ordering::Acquire);
    if p.is_null() {
        // SAFETY: anonymous zeroed memory (pages touched as the queue grows), never unmapped.
        let m = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                MAX * 8,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if m == libc::MAP_FAILED {
            return None;
        }
        match QUEUE.compare_exchange(
            core::ptr::null_mut(),
            m.cast(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => p = m.cast(),
            Err(other) => {
                // SAFETY: our own mapping, never published.
                unsafe { libc::munmap(m, MAX * 8) };
                p = other;
            }
        }
    }
    // SAFETY: MAX cells, published.
    Some(unsafe { core::slice::from_raw_parts(p, MAX) })
}

fn free_push(n: usize) {
    let Some(q) = queue() else { return };
    // kill-safe: a thread ended between its claim and its publish would stall the ring for good
    let _held = crate::sync::signals::Held::new();
    loop {
        let p = Q_TAIL.load(Ordering::Relaxed);
        let cell = &q[(p % MAX as u64) as usize];
        let want = 2 * (p / MAX as u64) as u32;
        let c = cell.load(Ordering::Acquire);
        if (c >> 32) as u32 == want {
            if Q_TAIL
                .compare_exchange_weak(p, p + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                cell.store(((want + 1) as u64) << 32 | n as u64, Ordering::Release);
                return;
            }
        } else {
            core::hint::spin_loop();
        }
    }
}

/// The oldest freed value with more than `distance` values freed after it.
fn free_pop(distance: u64) -> Option<usize> {
    let q = queue()?;
    // kill-safe: as in free_push
    let _held = crate::sync::signals::Held::new();
    loop {
        let p = Q_HEAD.load(Ordering::Relaxed);
        if Q_TAIL.load(Ordering::Acquire).saturating_sub(p) <= distance {
            return None;
        }
        let cell = &q[(p % MAX as u64) as usize];
        let want = 2 * (p / MAX as u64) as u32 + 1;
        let c = cell.load(Ordering::Acquire);
        if (c >> 32) as u32 != want {
            // its enqueuer has the position but has not written it yet: use a fresh value
            return None;
        }
        if Q_HEAD
            .compare_exchange_weak(p, p + 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            cell.store(((want + 1) as u64) << 32, Ordering::Release);
            return Some(c as u32 as usize);
        }
    }
}

/// The handle's object and attributes, or None (not a live local handle).
pub fn lookup(handle: u64) -> Option<LocalRef> {
    let s = slot(slot_index(handle)?, false)?;
    loop {
        let a = s.w0.load(Ordering::Acquire);
        if st_of(a) != ST_LIVE {
            return None;
        }
        let b = s.w1.load(Ordering::Acquire);
        let c = s.w2.load(Ordering::Acquire);
        if s.w0.load(Ordering::Acquire) == a {
            return Some(LocalRef {
                object: c as u32,
                access: (b >> 32) as u32,
                attrs: (b >> 8) as u8,
                kind: b as u8,
                hgen: gen_of(a),
            });
        }
    }
}

/// Whether `handle` still names `object` in generation `hgen` (lock-free; the owner calls it after
/// taking its reference, and retries on false).
pub fn still(handle: u64, hgen: u32, object: u32) -> bool {
    slot_index(handle)
        .and_then(|n| slot(n, false))
        .is_some_and(|s| {
            s.w0.load(Ordering::Acquire) == w0(hgen, ST_LIVE)
                && s.w2.load(Ordering::Acquire) as u32 == object
        })
}

/// Why a remove did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveError {
    /// not a live local handle (STATUS_INVALID_HANDLE)
    Invalid,
    /// protect-from-close is set (STATUS_HANDLE_NOT_CLOSABLE); the handle stays open
    Protected,
}

impl RemoveError {
    pub fn status(self) -> u32 {
        match self {
            RemoveError::Invalid => STATUS_INVALID_HANDLE,
            RemoveError::Protected => STATUS_HANDLE_NOT_CLOSABLE,
        }
    }
}

/// Removes `handle`: its generation is invalidated (and the value free for reuse) before this
/// returns the removed handle's contents; the caller then releases the object.
pub fn remove(handle: u64) -> Result<LocalRef, RemoveError> {
    remove_inner(handle, false)
}

/// As [`remove`], also when protect-from-close is set (`DUPLICATE_CLOSE_SOURCE` of a protected
/// source keeps it: callers use [`remove`]; this is for process teardown).
pub fn remove_any(handle: u64) -> Result<LocalRef, RemoveError> {
    remove_inner(handle, true)
}

fn remove_inner(handle: u64, protected_too: bool) -> Result<LocalRef, RemoveError> {
    let n = slot_index(handle).ok_or(RemoveError::Invalid)?;
    let s = slot(n, false).ok_or(RemoveError::Invalid)?;
    loop {
        let a = s.w0.load(Ordering::Acquire);
        if st_of(a) != ST_LIVE {
            return Err(RemoveError::Invalid);
        }
        let b = s.w1.load(Ordering::Acquire);
        let c = s.w2.load(Ordering::Acquire);
        if (b >> 8) as u8 & ATTR_PROTECT != 0 && !protected_too {
            if s.w0.load(Ordering::Acquire) == a {
                return Err(RemoveError::Protected);
            }
            continue;
        }
        if s.w0
            .compare_exchange(
                a,
                w0(gen_of(a).wrapping_add(1), ST_FREE),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            free_push(n);
            return Ok(LocalRef {
                object: c as u32,
                access: (b >> 32) as u32,
                attrs: (b >> 8) as u8,
                kind: b as u8,
                hgen: gen_of(a),
            });
        }
    }
}

/// Sets the attribute bits in `mask` to `value` (NtSetInformationObject); returns the old
/// attributes, or None for a value that is not a live local handle.
pub fn set_attrs(handle: u64, mask: u8, value: u8) -> Option<u8> {
    let s = slot(slot_index(handle)?, false)?;
    loop {
        let a = s.w0.load(Ordering::Acquire);
        if st_of(a) != ST_LIVE {
            return None;
        }
        let b = s.w1.load(Ordering::Acquire);
        let old = (b >> 8) as u8;
        let new = (b & !(0xff << 8)) | (((old & !mask) | (value & mask)) as u64) << 8;
        if s.w1
            .compare_exchange(b, new, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if s.w0.load(Ordering::Acquire) == a {
                return Some(old);
            }
            // the handle was removed (and maybe reused) meanwhile: undo on the slot we changed
            let _ =
                s.w1.compare_exchange(new, b, Ordering::AcqRel, Ordering::Relaxed);
            return None;
        }
    }
}

/// Every live local handle (process teardown, handle enumeration): calls `f(handle, ref)`.
pub fn for_each(mut f: impl FnMut(u32, LocalRef)) {
    let top = TOP.load(Ordering::Relaxed) as usize;
    for n in 0..top {
        let h = handle_of(n) as u64;
        if let Some(r) = lookup(h) {
            f(h as u32, r);
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_for_tests() {
    let top = (TOP.load(Ordering::Relaxed) as usize).min(MAX);
    for n in 0..top {
        if let Some(s) = slot(n, false) {
            let g = gen_of(s.w0.load(Ordering::Relaxed));
            s.w0.store(w0(g.wrapping_add(1), ST_FREE), Ordering::Relaxed);
        }
    }
    if let Some(q) = queue() {
        // every cell used so far (dequeued ones carry a later turn), so positions can restart at 0
        let t = Q_TAIL.load(Ordering::Relaxed).min(MAX as u64);
        for p in 0..t {
            q[(p % MAX as u64) as usize].store(0, Ordering::Relaxed);
        }
    }
    Q_HEAD.store(0, Ordering::Relaxed);
    Q_TAIL.store(0, Ordering::Relaxed);
    TOP.store(0, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obj::TEST_LOCK as LOCK;

    #[test]
    fn insert_lookup_remove() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        let a = insert(7, 0x1f0003, 0, 1).unwrap();
        let b = insert(8, 0x100002, ATTR_INHERIT, 2).unwrap();
        assert_eq!(a, HBASE + 4);
        assert_eq!(b, HBASE + 8);
        assert!(
            is_local(a as u64) && is_local(b as u64 | 3),
            "tag bits ignored"
        );
        let r = lookup(b as u64).unwrap();
        assert_eq!(
            (r.object, r.access, r.attrs, r.kind),
            (8, 0x100002, ATTR_INHERIT, 2)
        );
        assert_eq!(lookup(b as u64 | 1), Some(r));
        let ra = remove(a as u64).unwrap();
        assert_eq!(ra.object, 7);
        assert_eq!(remove(a as u64), Err(RemoveError::Invalid), "closed once");
        // not handed straight back: a never-used value comes next
        let c = insert(9, 0x1f0003, 0, 1).unwrap();
        assert_ne!(c, a);
        assert_eq!(c, HBASE + 12);
        assert_eq!(lookup(HBASE as u64), None);
        assert_eq!(lookup(HBASE as u64 + 4 + (MAX as u64) * 4), None);
        assert_eq!(remove(0x40), Err(RemoveError::Invalid));
    }

    /// Freed values come back in the order they were freed, and only after at least
    /// REUSE_DISTANCE others were freed after them (Wine's thread pool, K3's
    /// closed_values_are_not_reused_at_once).
    #[test]
    fn closed_values_come_back_fifo_after_the_reuse_distance() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        let d = REUSE_DISTANCE as usize;
        let hs: Vec<u32> = (0..d as u32 + 10)
            .map(|i| insert(i, 0, 0, 1).unwrap())
            .collect();
        // close and duplicate again, the thread pool's pattern: never the value just closed
        let h = hs[0];
        remove(h as u64).unwrap();
        let again = insert(1000, 0, 0, 1).unwrap();
        assert_ne!(again, h);
        // free the rest in a known order: the first freed comes back once d others followed it
        let order: Vec<u32> = hs[1..].to_vec();
        for &x in &order {
            remove(x as u64).unwrap();
        }
        // queue: h, order[0], ..., order[d + 8]: d + 10 values, so the first 10 are reusable
        let next: Vec<u32> = (0..10)
            .map(|i| insert(2000 + i, 0, 0, 1).unwrap())
            .collect();
        let mut want = vec![h];
        want.extend_from_slice(&order[..9]);
        assert_eq!(next, want, "FIFO");
        // now exactly d are queued: a fresh value again
        let fresh = insert(3000, 0, 0, 1).unwrap();
        assert!(!hs.contains(&fresh) && fresh != again);
        // generations differ from the earlier lifetimes of a reused value
        assert!(still(h as u64, lookup(h as u64).unwrap().hgen, 2000));
    }

    #[test]
    fn close_source_keeps_the_value() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        let h = insert(5, 0x1f0003, ATTR_INHERIT, 1).unwrap() as u64;
        let before = lookup(h).unwrap();
        let r = retarget(h, 0x100000, 0).unwrap();
        assert_eq!(
            (r.object, r.access, r.attrs, r.kind, r.hgen),
            (5, 0x100000, 0, 1, before.hgen)
        );
        assert!(still(h, before.hgen, 5), "the same handle for waiters");
        remove(h).unwrap();
        assert_eq!(retarget(h, 0, 0), None);
    }

    #[test]
    fn protection_and_attributes() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        let h = insert(1, 0x1f0003, 0, 1).unwrap() as u64;
        assert_eq!(set_attrs(h, ATTR_PROTECT, ATTR_PROTECT), Some(0));
        assert_eq!(remove(h), Err(RemoveError::Protected));
        assert_eq!(RemoveError::Protected.status(), STATUS_HANDLE_NOT_CLOSABLE);
        assert!(lookup(h).is_some(), "a protected handle stays open");
        assert_eq!(
            set_attrs(h, ATTR_PROTECT | ATTR_INHERIT, ATTR_INHERIT),
            Some(ATTR_PROTECT)
        );
        assert_eq!(lookup(h).unwrap().attrs, ATTR_INHERIT);
        assert!(remove(h).is_ok());
        assert_eq!(set_attrs(h, ATTR_PROTECT, ATTR_PROTECT), None);
        let p = insert(2, 0, ATTR_PROTECT, 1).unwrap() as u64;
        assert!(remove_any(p).is_ok());
    }

    #[test]
    fn still_detects_remove_and_reuse() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        let h = insert(42, 0, 0, 1).unwrap() as u64;
        let r = lookup(h).unwrap();
        assert!(still(h, r.hgen, 42));
        // remove + reuse for another object between the waiter's lookup and its ref
        remove(h).unwrap();
        assert!(!still(h, r.hgen, 42));
        // the value comes back once REUSE_DISTANCE others were freed after it
        let others: Vec<u32> = (0..=REUSE_DISTANCE as u32)
            .map(|i| insert(100 + i, 0, 0, 1).unwrap())
            .collect();
        for &o in &others {
            remove(o as u64).unwrap();
        }
        let h2 = insert(43, 0, 0, 1).unwrap() as u64;
        assert_eq!(h2, h);
        assert!(
            !still(h, r.hgen, 42),
            "the same value, another generation and object"
        );
        assert!(still(h, lookup(h).unwrap().hgen, 43));
    }

    #[test]
    fn races_have_one_winner() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        for round in 0..300u32 {
            let h = insert(round, 0, 0, 1).unwrap() as u64;
            let wins: usize = std::thread::scope(|sc| {
                let ts: Vec<_> = (0..4)
                    .map(|_| sc.spawn(move || remove(h).is_ok() as usize))
                    .collect();
                ts.into_iter().map(|t| t.join().unwrap()).sum()
            });
            assert_eq!(wins, 1);
        }
        // concurrent inserts never hand out one value twice
        reset_for_tests();
        let mut all: Vec<u32> = std::thread::scope(|sc| {
            let ts: Vec<_> = (0..4)
                .map(|t| {
                    sc.spawn(move || {
                        (0..500)
                            .map(|i| insert(t * 1000 + i, 0, 0, 1).unwrap())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            ts.into_iter().flat_map(|t| t.join().unwrap()).collect()
        });
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 2000);
        let mut n = 0;
        for_each(|_, _| n += 1);
        assert_eq!(n, 2000);
    }

    /// Random inserts/removes/attribute changes against a model: values, objects and attributes
    /// always agree; reuse follows the FIFO queue with the reuse distance.
    #[test]
    fn model() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut model: std::collections::BTreeMap<u32, (u32, u8)> = Default::default();
        let mut freed: std::collections::VecDeque<u32> = Default::default();
        let mut next_fresh = 0usize;
        for i in 0..20_000u32 {
            match rnd(4) {
                0 | 1 => {
                    let h = insert(i, 0x1f0003, 0, 1).unwrap();
                    let want = if freed.len() as u64 > REUSE_DISTANCE {
                        freed.pop_front().unwrap()
                    } else {
                        next_fresh += 1;
                        handle_of(next_fresh - 1)
                    };
                    assert_eq!(h, want);
                    model.insert(h, (i, 0));
                }
                2 => {
                    if let Some((&h, &(obj, attrs))) =
                        model.iter().nth(rnd(model.len().max(1) as u64) as usize)
                    {
                        match remove(h as u64) {
                            Ok(r) => {
                                assert_eq!(attrs & ATTR_PROTECT, 0);
                                assert_eq!(r.object, obj);
                                model.remove(&h);
                                freed.push_back(h);
                            }
                            Err(e) => {
                                assert_eq!(e, RemoveError::Protected);
                                assert_ne!(attrs & ATTR_PROTECT, 0);
                            }
                        }
                    }
                }
                _ => {
                    if let Some((&h, m)) = model.iter_mut().nth(rnd(64) as usize) {
                        let v = rnd(4) as u8;
                        assert_eq!(set_attrs(h as u64, 3, v), Some(m.1));
                        m.1 = v;
                    }
                }
            }
        }
        for (&h, &(obj, attrs)) in &model {
            let r = lookup(h as u64).unwrap();
            assert_eq!((r.object, r.attrs), (obj, attrs));
        }
    }
}
