// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.4b (docs/designs/k5-sections.md §10): handles this process created itself at an index the
//! server reserved for it, whose server object is still in the process's view queue.
//!
//! Until the server applies the queued creation, the mirror shows the index as reserved (not live)
//! with the generation the handle has. The process itself must already see the handle as live:
//! its own lookups (`obj::live`, the descriptor cache's generation, a queued close) consult this
//! table when the mirror entry is reserved with the same generation. Every request the process
//! sends drains the queue first, so the server never sees the handle before its object exists.
//!
//! A small fixed table (K5.4e has one or two creations in flight; K4.3-wide up to its pool of 32
//! opens): `(index + 1) << 32 | hgen`, `access | ty << 32` and the object's identity when the process
//! knows it (an opened published section; 0 otherwise) per entry, a spin lock around changes (taken
//! with every signal blocked: a thread suspended while holding it would stall its suspender),
//! lock-free reads that check the key word around the read of the value words.

use super::layout::{EntryVal, F_DEFER, F_LIVE, F_RESERVED};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const N: usize = 64;

static KEYS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static VALS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static OBJS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static LOCK: AtomicBool = AtomicBool::new(false);

fn key(index: usize, hgen: u32) -> u64 {
    ((index as u64 + 1) << 32) | hgen as u64
}

fn locked<R>(f: impl FnOnce() -> R) -> R {
    let _signals = crate::sig::Blocked::new();
    while LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let r = f();
    LOCK.store(false, Ordering::Release);
    r
}

/// Records that this process created handle index `index`, generation `hgen` (object type `ty`,
/// granted `access`, the object's identity `obj` as the mirror will show it, 0 when unknown). False
/// when the table is full (the caller then does not create locally).
/// `pending(index, hgen)` says whether an older record still matters (its mirror entry is still
/// reserved with that generation); records that no longer do are reused.
pub fn add(
    index: usize,
    hgen: u32,
    access: u32,
    ty: u8,
    obj: u64,
    pending: impl Fn(usize, u32) -> bool,
) -> bool {
    let k = key(index, hgen);
    let v = access as u64 | (ty as u64) << 32;
    locked(|| {
        // an older generation of the same index is gone: reuse its entry, else a free one, else
        // one whose creation the server has applied (or whose handle is closed)
        let same = KEYS
            .iter()
            .position(|kk| kk.load(Ordering::Relaxed) >> 32 == k >> 32);
        let free = || KEYS.iter().position(|kk| kk.load(Ordering::Relaxed) == 0);
        let done = || {
            KEYS.iter().position(|kk| {
                let cur = kk.load(Ordering::Relaxed);
                !pending((cur >> 32) as usize - 1, cur as u32)
            })
        };
        let Some(i) = same.or_else(free).or_else(done) else {
            return false;
        };
        KEYS[i].store(0, Ordering::Release);
        VALS[i].store(v, Ordering::Release);
        OBJS[i].store(obj, Ordering::Release);
        KEYS[i].store(k, Ordering::Release);
        true
    })
}

/// Forgets `(index, hgen)` (its creation was withdrawn, or the server's entry is live).
pub fn remove(index: usize, hgen: u32) {
    let k = key(index, hgen);
    locked(|| {
        for kk in &KEYS {
            if kk.load(Ordering::Relaxed) == k {
                kk.store(0, Ordering::Release);
            }
        }
    });
}

/// The entry the process sees for index `index` whose mirror entry is `e`: `e` itself when it is
/// live; when it is reserved and this process created a handle there with that generation, a live
/// entry with the handle's type and access (a close of it may be queued: the server applies the
/// creation before any queued close).
pub fn resolve(index: usize, e: EntryVal) -> Option<EntryVal> {
    if e.live() {
        return Some(e);
    }
    if e.flags & F_RESERVED == 0 {
        return None;
    }
    let k = key(index, e.hgen);
    for ((kk, vv), oo) in KEYS.iter().zip(&VALS).zip(&OBJS) {
        if kk.load(Ordering::Acquire) != k {
            continue;
        }
        let v = vv.load(Ordering::Acquire);
        let o = oo.load(Ordering::Acquire);
        if kk.load(Ordering::Acquire) != k {
            return None;
        }
        return Some(EntryVal {
            seq: e.seq,
            hgen: e.hgen,
            access: v as u32,
            // 0: not known (comparisons go to the server)
            obj: o,
            ty: (v >> 32) as u8,
            flags: F_LIVE | F_DEFER,
        });
    }
    None
}

#[cfg(test)]
pub(crate) fn reset_for_tests() {
    for k in &KEYS {
        k.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obj::layout::ty;

    #[test]
    fn reserved_entries_resolve_only_for_their_generation() {
        let _g = crate::obj::TEST_LOCK.lock().unwrap();
        reset_for_tests();
        let reserved =
            |hgen| EntryVal::from_fields(2, hgen, 0, (ty::SECTION as u64) << 8 | F_RESERVED as u64);
        let all = |_: usize, _: u32| true;
        assert!(resolve(40, reserved(7)).is_none(), "not created here");
        assert!(add(40, 7, 0xf000d, ty::SECTION, 0, all));
        let e = resolve(40, reserved(7)).unwrap();
        assert!(e.live() && e.flags & F_DEFER != 0);
        assert_eq!(
            e.obj, 0,
            "unknown identity: NtCompareObjects asks the server"
        );
        assert_eq!((e.hgen, e.access, e.ty), (7, 0xf000d, ty::SECTION));
        assert!(resolve(40, reserved(8)).is_none(), "another generation");
        assert!(resolve(41, reserved(7)).is_none(), "another index");
        let plain = EntryVal::from_fields(2, 7, 0, 0);
        assert!(resolve(40, plain).is_none(), "neither live nor reserved");
        let live = EntryVal::from_fields(4, 7, 5, (ty::SECTION as u64) << 8 | F_LIVE as u64);
        assert_eq!(
            resolve(40, live),
            Some(live),
            "the server's entry wins once live"
        );
        // a newer generation of the same index replaces the old record
        assert!(add(40, 9, 1, ty::SECTION, 0x55, all));
        assert!(resolve(40, reserved(7)).is_none());
        assert_eq!(resolve(40, reserved(9)).unwrap().access, 1);
        assert_eq!(
            resolve(40, reserved(9)).unwrap().obj,
            0x55,
            "the identity its maker knew"
        );
        assert_eq!(resolve(40, reserved(7)).map(|e| e.obj), None);
        remove(40, 9);
        assert!(resolve(40, reserved(9)).is_none());
        for i in 0..N {
            assert!(add(100 + i, 1, 0, ty::SECTION, 0, all));
        }
        assert!(!add(500, 1, 0, ty::SECTION, 0, all), "full");
        // records whose creation was applied make room
        assert!(add(500, 1, 0, ty::SECTION, 0, |i, _| i != 103));
        assert!(resolve(103, reserved(1)).is_none());
        assert!(resolve(500, reserved(1)).is_some());
        reset_for_tests();
    }
}
