// Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The object table (phase 2 of `docs/designs/wine-exit.md` §9 "WX-4 GDI engine"):
//! lock-free reference counts and lookups for win32u's GDI objects (brushes, pens, fonts,
//! bitmaps, regions, palettes, ...), next to the DC table of [`crate::objtab`].
//!
//! Wine keeps each object's selection count (`selcount`) and its delayed-delete flag
//! (`deleted`) in the object header and changes them under the process-wide `gdi_lock`
//! (`GDI_inc_ref_count`, `GDI_dec_ref_count`, `NtGdiDeleteObjectApp`); every lookup
//! (`GDI_GetObjPtr`, `get_any_obj_ptr`) holds that lock until `GDI_ReleaseObj`. With
//! `VMMATE_GDI_DC=1` this module owns that state instead, one atomic word per handle index:
//!
//! ```text
//!  63        48 47        32  26  25  24 23     16 15        0
//! +------------+------------+---+---+---+---------+-----------+
//! |    pins    |  selcount  | D | C | V | ext type|  unique   |
//! +------------+------------+---+---+---+---------+-----------+
//!   V = VALID (the handle names a live object), C = CLOSING (free_gdi_handle is waiting for
//!   the pins to drain; no new pin or reference), D = DELETED (DeleteObject was delayed)
//! ```
//!
//! - **Writers of identity.** Only win32u's `alloc_gdi_handle` ([`ObjState::set`]: object and
//!   funcs pointers first, then the word with release ordering) and `free_gdi_handle`
//!   ([`ObjState::clear`]: set CLOSING, wait until no pin is left, then zero) change V, the
//!   unique or the type, both under `gdi_lock`. The object is freed only after `clear` returns.
//! - **Reference counts** (`selcount`, Wine's WORD, wrapping like it) and DELETED change only by
//!   compare-and-swap on the word, so `GDI_inc_ref_count` / `GDI_dec_ref_count` /
//!   `GDI_get_ref_count` need no lock; `NtGdiDeleteObjectApp` (still under `gdi_lock`) decides
//!   "delete now" or "delay" with one CAS ([`ObjState::delete_check`]). The decrement that
//!   brings the count to 0 on a DELETED object with no pins clears DELETED and tells win32u to
//!   run the delayed delete, exactly as Wine's does.
//! - **Pins** are the lock-free lookup ([`ObjState::pin`]): +1 on the word's pin count after
//!   checking validity, unique and type. A pinned object cannot be freed (`clear` waits), and a
//!   delete that meets a pin is delayed like one that meets a selection; the last unpin then
//!   runs it. win32u pins only objects whose fields it reads are immutable after creation
//!   (brushes, pens, fonts: `GetObject`, the pattern read in `SelectBrush`/`SelectPen`), and a
//!   pinned section never takes `gdi_lock` and never touches caller memory (it copies to the
//!   stack first), so `clear`'s wait under `gdi_lock` cannot deadlock or wait on a fault.
//!   A delete decided "now" sets CLOSING in the same CAS ([`ObjState::delete_check`]: only
//!   with no pin and no selection), so no pin can start between that decision and
//!   `free_gdi_handle`: `clear` never waits on a pin in win32u's protocol, and a pinned holder
//!   that is suspended (SuspendThread) only delays its object's delete, never blocks
//!   `gdi_lock` (followups-1101; before, a pin taken in that window made `clear` spin under
//!   the lock until the holder ran again).
//! - **Full handles for anything that can run a delayed delete.** [`ObjState::dec`],
//!   [`ObjState::pin`] and [`ObjState::unpin`] refuse a short handle (high word 0: a miss, the
//!   locked path finds the entry and retries with the full one), so the `RunDelete` they
//!   return always belongs to a full handle and win32u's `NtGdiDeleteObjectApp(handle)` cannot
//!   hit an object that took over the index meanwhile.
//!   Bitmaps (SelectBitmap's "not selected elsewhere" check needs the lock across the select)
//!   and regions (changed in place under the lock) keep Wine's locked lookups; their reference
//!   counts use the word like everything else.
//! - **Misses.** Every function here reports a miss (bad handle, CLOSING, a handle this table
//!   never saw); win32u then takes `gdi_lock`, finds the entry, retries with the full handle
//!   (decisive: set and clear happen under that lock) and only for handles the table never knew
//!   falls back to the header fields. So the shadow and the header never both hold one handle's
//!   count, with one exception: an object doomed by `delete_check` (CLOSING, count 0) is
//!   counted in its header until `free_gdi_handle` (an app selecting an object it deleted); the
//!   header's decrement at 0 is skipped, not wrapped, in win32u.
//!
//! The ABA window is the DC table's: a reader that loaded a word, then lost the CPU while the
//! index was freed and reallocated 127 times (Wine's generation wraps at 0x80), would match the
//! new object; its CAS still acts on the live word, so the worst case is a reference on the new
//! object, as with Wine's own short handles.

use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

const UNIQUE_MASK: u64 = 0xffff;
const EXT_SHIFT: u32 = 16;
/// The handle names a live object.
pub const VALID: u64 = 1 << 24;
/// `free_gdi_handle` is waiting for the pins to drain.
pub const CLOSING: u64 = 1 << 25;
/// `DeleteObject` was delayed (selected or pinned).
pub const DELETED: u64 = 1 << 26;
/// Identity bits: what `set` writes and only `clear` removes.
const IDENTITY: u64 = VALID | 0xff << EXT_SHIFT | UNIQUE_MASK;
const SEL_SHIFT: u32 = 32;
const PIN_SHIFT: u32 = 48;
const FIELD: u64 = 0xffff;

fn sel(w: u64) -> u64 {
    (w >> SEL_SHIFT) & FIELD
}

fn pins(w: u64) -> u64 {
    (w >> PIN_SHIFT) & FIELD
}

fn with_sel(w: u64, s: u64) -> u64 {
    (w & !(FIELD << SEL_SHIFT)) | (s & FIELD) << SEL_SHIFT
}

fn with_pins(w: u64, p: u64) -> u64 {
    (w & !(FIELD << PIN_SHIFT)) | (p & FIELD) << PIN_SHIFT
}

/// Result of [`ObjState::dec`] / [`ObjState::unpin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Put {
    /// Not this table's handle (or CLOSING): win32u decides under its lock.
    Miss = 0,
    /// Done.
    Done = 1,
    /// Done, and the object's delayed DeleteObject must run now (caller: NtGdiDeleteObjectApp).
    RunDelete = 2,
}

/// The per-handle words and the object/funcs pointers they name.
pub struct ObjState {
    w: Box<[AtomicU64]>,
    obj: Box<[AtomicPtr<u8>]>,
    funcs: Box<[AtomicPtr<u8>]>,
}

/// A zeroed boxed slice of `n` atomics from calloc (lazy zero pages).
fn zeroed_slice<T>(n: usize) -> Option<Box<[T]>> {
    let bytes = n.checked_mul(size_of::<T>())?;
    let p = crate::objtab::calloc_zeroed(bytes)?.cast::<T>();
    // SAFETY: T is an atomic integer/pointer (all-zero is valid); the allocation is zeroed, has
    // exactly the slice's size and the global allocator's align 8 = align_of::<T>(), so the Box
    // owns it as if it had allocated it.
    Some(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(p, n)) })
}

impl ObjState {
    /// A table for `max_handles` handle indexes (None: no memory).
    pub fn new(max_handles: u32) -> Option<ObjState> {
        let n = max_handles as usize;
        Some(ObjState {
            w: zeroed_slice(n)?,
            obj: zeroed_slice(n)?,
            funcs: zeroed_slice(n)?,
        })
    }

    fn word(&self, handle: u32) -> Option<&AtomicU64> {
        self.w.get((handle & 0xffff) as usize)
    }

    /// The word names a live, not closing object and the handle's high word matches (0 matches
    /// any, as Wine's `handle_entry`).
    fn names(w: u64, handle: u32) -> bool {
        let hi = (handle >> 16) as u64;
        w & (VALID | CLOSING) == VALID && (hi == 0 || hi == w & UNIQUE_MASK)
    }

    /// `alloc_gdi_handle` (under `gdi_lock`): index `index` now names `obj` (selcount 0).
    pub fn set(&self, index: u32, unique: u16, ext_type: u8, obj: *mut u8, funcs: *const u8) {
        let (Some(w), Some(o), Some(f)) = (
            self.w.get(index as usize),
            self.obj.get(index as usize),
            self.funcs.get(index as usize),
        ) else {
            return;
        };
        o.store(obj, Ordering::Relaxed);
        f.store(funcs.cast_mut(), Ordering::Relaxed);
        w.store(
            VALID | (ext_type as u64) << EXT_SHIFT | unique as u64,
            Ordering::Release,
        );
    }

    /// `init_stock_objects` sets a stock object's `StockFlag`, which is part of the handle's
    /// unique (bit 7): the word follows it, counts and pins kept.
    pub fn restamp(&self, index: u32, unique: u16) {
        let Some(w) = self.w.get(index as usize) else {
            return;
        };
        let mut cur = w.load(Ordering::Relaxed);
        while cur & VALID != 0 {
            let new = (cur & !UNIQUE_MASK) | unique as u64;
            match w.compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return,
                Err(c) => cur = c,
            }
        }
    }

    /// `free_gdi_handle` (under `gdi_lock`, before the object is freed): no new pin or reference
    /// from now on; returns once no pin is left. A pinned section is a few loads and a copy.
    pub fn clear(&self, index: u32) {
        let Some(w) = self.w.get(index as usize) else {
            return;
        };
        let mut spins = 0u32;
        let mut cur = w.load(Ordering::Acquire);
        loop {
            if cur & VALID == 0 || pins(cur) == 0 {
                match w.compare_exchange_weak(cur, 0, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return,
                    Err(c) => cur = c,
                }
                continue;
            }
            if cur & CLOSING == 0 {
                match w.compare_exchange_weak(
                    cur,
                    cur | CLOSING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => cur |= CLOSING,
                    Err(c) => cur = c,
                }
                continue;
            }
            spins += 1;
            if spins < 128 {
                core::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
            cur = w.load(Ordering::Acquire);
        }
    }

    /// CAS loop over the word of `handle` while it names a live object; `f` returns the new
    /// word or None (give up). Returns (old, new) on success.
    #[inline(always)]
    fn update(&self, handle: u32, mut f: impl FnMut(u64) -> Option<u64>) -> Option<(u64, u64)> {
        let w = self.word(handle)?;
        let mut cur = w.load(Ordering::Relaxed);
        loop {
            if !Self::names(cur, handle) {
                return None;
            }
            let new = f(cur)?;
            match w.compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some((cur, new)),
                Err(c) => cur = c,
            }
        }
    }

    /// `GDI_inc_ref_count`: false on a miss.
    pub fn inc(&self, handle: u32) -> bool {
        self.update(handle, |w| Some(with_sel(w, sel(w) + 1)))
            .is_some()
    }

    /// `GDI_dec_ref_count` (full handles only: a short one is a miss, see the module docs). A
    /// count already at 0 (Wine asserts) stays 0: no borrow into the pin field, no delete.
    pub fn dec(&self, handle: u32) -> Put {
        if handle >> 16 == 0 {
            return Put::Miss;
        }
        match self.update(handle, |w| {
            let s = sel(w);
            if s == 0 {
                return Some(w);
            }
            let n = with_sel(w, s - 1);
            Some(if s == 1 && pins(w) == 0 && w & DELETED != 0 {
                n & !DELETED
            } else {
                n
            })
        }) {
            None => Put::Miss,
            Some((old, new)) if old & DELETED != 0 && new & DELETED == 0 => Put::RunDelete,
            Some(_) => Put::Done,
        }
    }

    /// `GDI_get_ref_count`.
    pub fn get(&self, handle: u32) -> Option<u32> {
        let w = self.word(handle)?.load(Ordering::Acquire);
        Self::names(w, handle).then_some(sel(w) as u32)
    }

    /// `NtGdiDeleteObjectApp` (under `gdi_lock`, full handle): Some(true) delayed (selected or
    /// pinned: DELETED set), Some(false) delete now (CLOSING set in the same CAS: no pin or
    /// reference from now on, so `free_gdi_handle`'s [`ObjState::clear`] finds no pin to wait
    /// for), None a miss.
    pub fn delete_check(&self, handle: u32) -> Option<bool> {
        let (_, new) = self.update(handle, |w| {
            Some(if sel(w) != 0 || pins(w) != 0 {
                w | DELETED
            } else {
                (w & !DELETED) | CLOSING
            })
        })?;
        Some(new & DELETED != 0)
    }

    /// The lock-free lookup: pins the object if the handle names one whose ext type is one of
    /// `types` (up to four non-zero bytes), also taking a reference if `add_ref`. Returns the
    /// object and its ext type, or None (a miss: Wine's locked lookup decides).
    /// Full handles only (the unpin's delayed delete runs on the caller's handle).
    pub fn pin(&self, handle: u32, types: u32, add_ref: bool) -> Option<(*mut u8, u8)> {
        if handle >> 16 == 0 {
            return None;
        }
        let (_, new) = self.update(handle, |w| {
            let ext = ((w >> EXT_SHIFT) & 0xff) as u32;
            if ext == 0 || !types.to_le_bytes().contains(&(ext as u8)) {
                return None;
            }
            let p = pins(w);
            if p == FIELD {
                return None;
            }
            let n = with_pins(w, p + 1);
            Some(if add_ref { with_sel(n, sel(w) + 1) } else { n })
        })?;
        // the pin keeps the index from being cleared, so the pointer is the one `set` stored
        // before the word this CAS acted on
        let obj = self.obj[(handle & 0xffff) as usize].load(Ordering::Relaxed);
        Some((obj, ((new >> EXT_SHIFT) & 0xff) as u8))
    }

    /// Gives a pin back: the full handle that was pinned (the pin kept its identity, so a
    /// `RunDelete` names exactly that object).
    pub fn unpin(&self, handle: u32) -> Put {
        let Some(w) = self.word(handle) else {
            return Put::Miss;
        };
        let hi = (handle >> 16) as u64;
        let mut cur = w.load(Ordering::Relaxed);
        loop {
            if cur & VALID == 0 || pins(cur) == 0 || hi != cur & UNIQUE_MASK {
                return Put::Miss; // not a pin of ours: a caller bug; change nothing
            }
            let p = pins(cur) - 1;
            let mut new = with_pins(cur, p);
            let run = p == 0 && sel(cur) == 0 && cur & DELETED != 0 && cur & CLOSING == 0;
            if run {
                new &= !DELETED;
            }
            match w.compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return if run { Put::RunDelete } else { Put::Done },
                Err(c) => cur = c,
            }
        }
    }

    /// `NtGdiExtGetObjectW`'s lookup: the object's funcs (non-null) and its full handle, or None.
    pub fn funcs(&self, handle: u32) -> Option<(*const u8, u32)> {
        let wa = self.word(handle)?;
        let w1 = wa.load(Ordering::Acquire);
        if !Self::names(w1, handle) {
            return None;
        }
        let f = self.funcs[(handle & 0xffff) as usize].load(Ordering::Acquire);
        // the funcs pointer belongs to w1's object if the identity did not change meanwhile
        // (set writes it before its release store; acquire above and here order the reads)
        let w2 = wa.load(Ordering::Acquire);
        if w2 & (IDENTITY | CLOSING) != w1 & (IDENTITY | CLOSING) || f.is_null() {
            return None;
        }
        Some((f, (handle & 0xffff) | ((w1 & UNIQUE_MASK) as u32) << 16))
    }
}

fn state() -> Option<&'static ObjState> {
    crate::objtab::table_ref().map(|t| &t.objs)
}

/// `alloc_gdi_handle` (under `gdi_lock`), every object type: the DC table's shadow and the
/// object state.
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_handle_set_v2(
    index: u32,
    unique: u16,
    ext_type: u8,
    obj: *mut u8,
    funcs: *const u8,
) {
    if let Some(t) = crate::objtab::table_ref() {
        t.handle_set(index, unique, ext_type, obj);
        t.objs.set(index, unique, ext_type, obj, funcs);
    }
}

/// `init_stock_objects` after setting a stock object's `StockFlag` (part of the unique).
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_handle_restamp(index: u32, unique: u16) {
    if let Some(s) = state() {
        s.restamp(index, unique)
    }
}

/// `GDI_inc_ref_count`: 1 done, 0 miss.
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_ref_inc(handle: u32) -> i32 {
    state().is_some_and(|s| s.inc(handle)) as i32
}

/// `GDI_dec_ref_count`: [`Put`].
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_ref_dec(handle: u32) -> i32 {
    state().map_or(Put::Miss, |s| s.dec(handle)) as i32
}

/// `GDI_get_ref_count`: 1 and `*count`, or 0 (miss).
///
/// # Safety
/// `count` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_gdi_ref_get(handle: u32, count: *mut u32) -> i32 {
    match state().and_then(|s| s.get(handle)) {
        Some(c) if !count.is_null() => {
            // SAFETY: the function's contract.
            unsafe { count.write(c) };
            1
        }
        _ => 0,
    }
}

/// `NtGdiDeleteObjectApp` (under `gdi_lock`): 1 delayed, 0 delete now, -1 miss.
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_obj_delete(handle: u32) -> i32 {
    match state().and_then(|s| s.delete_check(handle)) {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

/// The lock-free lookup ([`ObjState::pin`]); null = miss. `ext_type` may be null.
///
/// # Safety
/// `ext_type` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_gdi_obj_pin(
    handle: u32,
    types: u32,
    add_ref: u32,
    ext_type: *mut u32,
) -> *mut u8 {
    match state().and_then(|s| s.pin(handle, types, add_ref != 0)) {
        Some((p, t)) => {
            if !ext_type.is_null() {
                // SAFETY: the function's contract.
                unsafe { ext_type.write(t as u32) };
            }
            p
        }
        None => core::ptr::null_mut(),
    }
}

/// [`ObjState::unpin`]: [`Put`].
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_obj_unpin(handle: u32) -> i32 {
    state().map_or(Put::Miss, |s| s.unpin(handle)) as i32
}

/// `NtGdiExtGetObjectW`: the funcs pointer and `*full`, or null (miss).
///
/// # Safety
/// `full` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_gdi_obj_funcs(handle: u32, full: *mut u32) -> *const u8 {
    match state().and_then(|s| s.funcs(handle)) {
        Some((f, h)) if !full.is_null() => {
            // SAFETY: the function's contract.
            unsafe { full.write(h) };
            f
        }
        _ => core::ptr::null(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32};

    const BRUSH: u8 = 0x10;
    const PEN: u8 = 0x30;
    const EXTPEN: u8 = 0x50;
    const FONT: u8 = 0x0a;

    fn h(index: u32, unique: u16) -> u32 {
        index | (unique as u32) << 16
    }

    #[test]
    fn refcounts_and_delayed_delete() {
        let s = ObjState::new(64).unwrap();
        let mut obj = [0u8; 16];
        s.set(5, 0x1005, BRUSH, obj.as_mut_ptr(), 0x1000 as *const u8);
        let hb = h(5, 0x1005);
        assert_eq!(s.get(hb), Some(0));
        assert_eq!(s.get(5), Some(0)); // short handle
        assert_eq!(s.get(h(5, 0x2005)), None); // wrong unique
        assert_eq!(s.get(6), None);
        assert!(s.inc(hb) && s.inc(5));
        assert_eq!(s.get(hb), Some(2));
        // delete while selected: delayed
        assert_eq!(s.delete_check(hb), Some(true));
        assert_eq!(s.dec(hb), Put::Done);
        assert_eq!(s.dec(hb), Put::RunDelete);
        // dec at 0 (Wine asserts) changes nothing
        assert_eq!(s.dec(hb), Put::Done);
        assert_eq!(s.get(hb), Some(0));
        // the delayed delete runs: count 0, DELETED cleared -> delete now, and doomed: no
        // reference or pin from here to free_gdi_handle (the locked path decides)
        assert_eq!(s.delete_check(hb), Some(false));
        assert_eq!(s.get(hb), None);
        assert!(!s.inc(hb));
        assert_eq!(s.delete_check(hb), None, "decided once");
        s.clear(5);
        assert_eq!(s.get(hb), None);
        assert!(!s.inc(hb));
        assert_eq!(s.dec(hb), Put::Miss);
        assert_eq!(s.delete_check(hb), None);
    }

    #[test]
    fn stock_flag_restamp_keeps_counts() {
        let s = ObjState::new(64).unwrap();
        let mut obj = [0u8; 16];
        // a stock font: unique 0x010a (generation 1, ext type 0x0a), then StockFlag (0x80)
        s.set(45, 0x010a, FONT, obj.as_mut_ptr(), 0x1000 as *const u8);
        assert!(s.inc(h(45, 0x010a)));
        s.restamp(45, 0x018a);
        assert!(!s.inc(h(45, 0x010a))); // the old handle is gone, as in Wine's handle_entry
        assert!(s.inc(h(45, 0x018a)));
        assert_eq!(s.get(45), Some(2));
        assert_eq!(
            s.funcs(h(45, 0x018a)),
            Some((0x1000 as *const u8, h(45, 0x018a)))
        );
        assert!(s.pin(h(45, 0x018a), FONT as u32, false).is_some());
        assert_eq!(s.unpin(h(45, 0x018a)), Put::Done);
        s.clear(45);
        s.restamp(45, 0x018a); // a free index stays free
        assert_eq!(s.w[45].load(Ordering::Relaxed), 0);
    }

    #[test]
    fn selcount_wraps_like_wine_word_without_touching_pins() {
        let s = ObjState::new(8).unwrap();
        let mut obj = [0u8; 16];
        s.set(1, 0x0101, FONT, obj.as_mut_ptr(), core::ptr::null());
        for _ in 0..0xffff {
            assert!(s.inc(1));
        }
        assert_eq!(s.get(1), Some(0xffff));
        assert!(s.inc(1));
        assert_eq!(s.get(1), Some(0));
        assert_eq!(pins(s.w[1].load(Ordering::Relaxed)), 0);
        assert!(s.pin(h(1, 0x0101), FONT as u32, true).is_some());
        assert_eq!(s.get(1), Some(1));
        assert_eq!(pins(s.w[1].load(Ordering::Relaxed)), 1);
        assert_eq!(s.unpin(h(1, 0x0101)), Put::Done);
        assert_eq!(s.w[1].load(Ordering::Relaxed) & !IDENTITY, 1 << SEL_SHIFT);
    }

    #[test]
    fn pins_check_type_and_delay_delete() {
        let s = ObjState::new(8).unwrap();
        let mut obj = [7u8; 16];
        let p = obj.as_mut_ptr();
        let hp = h(2, 0x0302);
        s.set(2, 0x0302, EXTPEN, p, 0x2000 as *const u8);
        assert!(s.pin(hp, BRUSH as u32, false).is_none());
        let types = PEN as u32 | (EXTPEN as u32) << 8;
        assert_eq!(s.pin(hp, types, false), Some((p, EXTPEN)));
        assert_eq!(s.funcs(2), Some((0x2000 as *const u8, hp)));
        // a pin delays the delete; the last unpin runs it
        assert_eq!(s.delete_check(hp), Some(true));
        assert_eq!(s.get(2), Some(0)); // pins are not selections
        assert_eq!(s.unpin(hp), Put::RunDelete);
        // unpin with no pin: refused, nothing changes
        assert_eq!(s.unpin(hp), Put::Miss);
        // pin + reference: the unpin leaves the reference, no delete
        assert!(s.pin(hp, types, true).is_some());
        assert_eq!(s.delete_check(hp), Some(true));
        assert_eq!(s.unpin(hp), Put::Done);
        assert_eq!(s.dec(hp), Put::RunDelete);
        assert_eq!(s.delete_check(hp), Some(false));
        // null funcs: no fast GetObject
        s.clear(2);
        s.set(2, 0x0402, BRUSH, p, core::ptr::null());
        assert_eq!(s.funcs(2), None);
        assert_eq!(s.funcs(h(2, 0x0302)), None);
    }

    #[test]
    fn clear_waits_for_pins_and_refuses_new_ones() {
        let s = Arc::new(ObjState::new(8).unwrap());
        let mut obj = [0u8; 16];
        let hb = h(3, 0x0103);
        s.set(3, 0x0103, BRUSH, obj.as_mut_ptr(), core::ptr::null());
        assert!(s.pin(hb, BRUSH as u32, false).is_some());
        let done = Arc::new(AtomicBool::new(false));
        let t = {
            let (s, done) = (s.clone(), done.clone());
            std::thread::spawn(move || {
                s.clear(3);
                done.store(true, Ordering::SeqCst);
            })
        };
        // wait until the clearer has set CLOSING
        while s.w[3].load(Ordering::SeqCst) & CLOSING == 0 {
            std::thread::yield_now();
        }
        assert!(!done.load(Ordering::SeqCst));
        assert!(s.pin(hb, BRUSH as u32, false).is_none());
        assert!(!s.inc(3));
        assert_eq!(s.get(3), None);
        assert_eq!(s.unpin(hb), Put::Done);
        t.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
        assert_eq!(s.w[3].load(Ordering::SeqCst), 0);
    }

    /// The delayed delete runs on the caller's handle: a short handle (index only) could name
    /// an object that took over the index meanwhile, so everything that can return
    /// `RunDelete` takes full handles only (a short one misses: the locked path, which makes it
    /// full).
    #[test]
    fn delayed_delete_needs_the_full_handle() {
        let s = ObjState::new(8).unwrap();
        let mut obj = [0u8; 16];
        let hb = h(4, 0x0110);
        s.set(4, 0x0110, BRUSH, obj.as_mut_ptr(), core::ptr::null());
        assert!(s.inc(hb));
        assert_eq!(s.delete_check(hb), Some(true));
        assert_eq!(s.dec(4), Put::Miss, "short handle: the locked path decides");
        assert!(s.pin(4, BRUSH as u32, false).is_none());
        assert_eq!(s.get(hb), Some(1), "the miss changed nothing");
        // an unpin must name the pinned object exactly
        assert!(s.pin(hb, BRUSH as u32, false).is_some());
        assert_eq!(s.unpin(4), Put::Miss);
        assert_eq!(s.unpin(h(4, 0x0210)), Put::Miss);
        assert_eq!(s.unpin(hb), Put::Done);
        assert_eq!(s.dec(hb), Put::RunDelete);
    }

    /// A decrement at 0 (an unbalanced release; Wine asserts) never borrows from the pin field,
    /// never clears DELETED and never runs a delete, even with a pin and DELETED set.
    #[test]
    fn dec_at_zero_does_not_underflow() {
        let s = ObjState::new(8).unwrap();
        let mut obj = [0u8; 16];
        let hb = h(6, 0x0110);
        s.set(6, 0x0110, BRUSH, obj.as_mut_ptr(), core::ptr::null());
        assert!(s.pin(hb, BRUSH as u32, false).is_some());
        assert_eq!(s.delete_check(hb), Some(true)); // pinned: delayed
        let before = s.w[6].load(Ordering::SeqCst);
        for _ in 0..3 {
            assert_eq!(s.dec(hb), Put::Done);
        }
        let after = s.w[6].load(Ordering::SeqCst);
        assert_eq!(after, before);
        assert_eq!((sel(after), pins(after)), (0, 1));
        assert_ne!(after & DELETED, 0);
        // the pin's release still runs the delayed delete, once
        assert_eq!(s.unpin(hb), Put::RunDelete);
        assert_eq!(s.dec(hb), Put::Done);
        assert_eq!(s.delete_check(hb), Some(false));
    }

    /// A pinned holder that is suspended (SuspendThread between pin and unpin) must not block
    /// the deleter: its delete is delayed (no free), and once a delete is decided no new pin
    /// can start, so `free_gdi_handle`'s clear never waits under gdi_lock.
    #[test]
    fn suspended_pin_holder_never_blocks_the_free() {
        let s = Arc::new(ObjState::new(8).unwrap());
        let mut obj = [0u8; 16];
        let hb = h(7, 0x0110);
        s.set(7, 0x0110, BRUSH, obj.as_mut_ptr(), core::ptr::null());
        // the "suspended" holder: pinned, never unpins during the deletes below
        assert!(s.pin(hb, BRUSH as u32, false).is_some());
        assert_eq!(
            s.delete_check(hb),
            Some(true),
            "pinned: delayed, nothing to free"
        );
        // it resumes: its unpin runs the delete, which decides "now" and dooms the handle
        assert_eq!(s.unpin(hb), Put::RunDelete);
        assert_eq!(s.delete_check(hb), Some(false));
        // a reader arriving between the decision and free_gdi_handle (and then suspended) gets
        // no pin, so the free cannot wait on it
        assert!(s.pin(hb, BRUSH as u32, false).is_none());
        assert!(s.pin(hb, BRUSH as u32, true).is_none());
        let (tx, rx) = std::sync::mpsc::channel();
        let t = {
            let s = s.clone();
            std::thread::spawn(move || {
                s.clear(7);
                tx.send(()).unwrap();
            })
        };
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("free_gdi_handle blocked on a pin");
        t.join().unwrap();
        assert_eq!(s.w[7].load(Ordering::SeqCst), 0);
    }

    /// `cargo test --release -p vmmate-gdi --lib bench_select -- --ignored --nocapture`: one
    /// SelectObject's object-table work (lookup + reference, later the old object's release) in
    /// Wine's protocol (lock, find, check type, unlock; lock, ++selcount, unlock; lock, --selcount
    /// and the deleted check, unlock: a pthread mutex as gdi_lock) vs this table (pin + reference,
    /// unpin, dec), single thread.
    #[test]
    #[ignore]
    fn bench_select() {
        let s = ObjState::new(64).unwrap();
        let mut objs = vec![[0u64; 4]; 32];
        // Wine's side: header {funcs, selcount: u16, flags: u16} per object, entries {obj, type|unique}
        let mut entries = vec![[0u64; 2]; 64];
        for i in 0..32u32 {
            s.set(
                i,
                0x0110,
                BRUSH,
                objs[i as usize].as_mut_ptr().cast(),
                core::ptr::null(),
            );
            entries[i as usize] = [objs[i as usize].as_mut_ptr() as u64, 0x0110 | 1 << 32];
        }
        let n = 10_000_000u32;
        let mut m: libc::pthread_mutex_t = libc::PTHREAD_MUTEX_INITIALIZER;
        let wine = |m: &mut libc::pthread_mutex_t| {
            let mut sum = 0u64;
            for k in 0..n {
                let h = 0x0110_0000 | (k & 31);
                let find = |h: u32| {
                    let e = &entries[(h & 0xffff) as usize];
                    (e[1] >> 32 != 0 && (h >> 16 == 0 || h >> 16 == e[1] as u32 & 0xffff))
                        .then_some(e[0] as *mut u64)
                };
                // SAFETY: a valid mutex of this thread; the objects are live entries of `objs`
                unsafe {
                    libc::pthread_mutex_lock(m);
                    let o = find(h).unwrap();
                    sum += o.add(1).read() & 0xffff;
                    libc::pthread_mutex_unlock(m);
                    libc::pthread_mutex_lock(m);
                    let o = find(h).unwrap();
                    o.add(1).write(o.add(1).read() + 1);
                    libc::pthread_mutex_unlock(m);
                    libc::pthread_mutex_lock(m);
                    let o = find(h).unwrap();
                    let c = o.add(1).read() - 1;
                    o.add(1).write(c);
                    if c & 0xffff == 0 && c >> 16 & 2 != 0 {
                        sum += 1;
                    }
                    libc::pthread_mutex_unlock(m);
                }
            }
            sum
        };
        let fast = || {
            let mut sum = 0u64;
            for k in 0..n {
                let h = 0x0110_0000 | (k & 31);
                let (p, _) = s.pin(h, BRUSH as u32, true).unwrap();
                assert!(!p.is_null());
                assert_eq!(s.unpin(h), Put::Done);
                if s.dec(h) == Put::RunDelete {
                    sum += 1;
                }
            }
            sum
        };
        for round in 0..3 {
            let t0 = std::time::Instant::now();
            let a = wine(&mut m);
            let tw = t0.elapsed().as_secs_f64() * 1e9 / n as f64;
            let t0 = std::time::Instant::now();
            let b = fast();
            let tf = t0.elapsed().as_secs_f64() * 1e9 / n as f64;
            assert_eq!(a, b);
            println!("round {round}: Wine protocol {tw:.2} ns, lock-free {tf:.2} ns per select");
        }
    }

    /// Threads creating, selecting (pin + reference, unpin, later release), reading (pin) and
    /// deleting objects through this table, with win32u's protocol around it: a mutex standing
    /// in for gdi_lock around set/clear and the delete decision, a free list of indexes with
    /// generations, objects that are poisoned when freed. Any pin that reaches a freed object,
    /// any lost delete (leak) or double delete fails.
    #[test]
    fn stress_create_select_delete() {
        const N: u32 = 8;
        const THREADS: usize = 6;
        let iters: u32 = std::env::var("VMMATE_GDI_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3)
            * 20_000;
        struct Obj {
            alive: AtomicU32, // 0x600d while live, 0xdead after free
            index: u32,
        }
        struct World {
            s: ObjState,
            lock: std::sync::Mutex<(Vec<u32>, Vec<u16>)>, // free indexes, generations
            objs: Vec<AtomicPtr<Obj>>,
            created: AtomicU32,
            freed: AtomicU32,
            handles: Vec<AtomicU32>, // published handles (0 = none)
        }
        let world = Arc::new(World {
            s: ObjState::new(N).unwrap(),
            lock: std::sync::Mutex::new(((0..N).collect(), vec![0; N as usize])),
            objs: (0..N)
                .map(|_| AtomicPtr::new(core::ptr::null_mut()))
                .collect(),
            created: AtomicU32::new(0),
            freed: AtomicU32::new(0),
            handles: (0..N).map(|_| AtomicU32::new(0)).collect(),
        });
        // a pinned section that lasts a while (a deleter gets the time to free the object under
        // it if clear() did not wait)
        fn still_alive(o: &Obj) {
            for _ in 0..4 {
                assert_eq!(
                    o.alive.load(Ordering::SeqCst),
                    0x600d,
                    "pinned object freed"
                );
                for _ in 0..64 {
                    core::hint::spin_loop();
                }
            }
        }
        // win32u's NtGdiDeleteObjectApp + BRUSH_DeleteObject
        fn delete(w: &World, handle: u32) {
            let obj;
            {
                let mut g = w.lock.lock().unwrap();
                match w.s.delete_check(handle) {
                    Some(false) => {}
                    _ => return, // delayed or gone
                }
                drop(g);
                // (Wine drops the lock between the decision and free_gdi_handle)
                g = w.lock.lock().unwrap();
                let i = handle & 0xffff;
                let cur = w.s.w[i as usize].load(Ordering::Acquire);
                if cur & VALID == 0 || cur & UNIQUE_MASK != (handle >> 16) as u64 {
                    return; // someone else freed it
                }
                w.s.clear(i);
                obj = w.objs[i as usize].swap(core::ptr::null_mut(), Ordering::AcqRel);
                g.0.push(i);
            }
            // SAFETY: the object was created by Box::into_raw below and is now unreachable
            // through the table (clear waited for pins).
            let o = unsafe { &*obj };
            assert_eq!(
                o.alive.swap(0xdead, Ordering::SeqCst),
                0x600d,
                "double free"
            );
            w.freed.fetch_add(1, Ordering::Relaxed);
            // leak the allocation (poisoned) so a late reader sees 0xdead rather than reused
            // memory: the assertion is on the poison
        }
        let threads: Vec<_> = (0..THREADS)
            .map(|tn| {
                let w = world.clone();
                std::thread::spawn(move || {
                    let mut rng = 0x9e37_79b9u32.wrapping_mul(tn as u32 + 1);
                    let mut selected: Vec<u32> = Vec::new();
                    for _ in 0..iters {
                        rng ^= rng << 13;
                        rng ^= rng >> 17;
                        rng ^= rng << 5;
                        let slot = (rng >> 8) % N;
                        match rng % 8 {
                            0 => {
                                // create
                                let mut g = w.lock.lock().unwrap();
                                if let Some(i) = g.0.pop() {
                                    g.1[i as usize] = (g.1[i as usize] + 1) % 0x80 + 1;
                                    let unique = g.1[i as usize] << 8 | BRUSH as u16;
                                    let o = Box::into_raw(Box::new(Obj {
                                        alive: AtomicU32::new(0x600d),
                                        index: i,
                                    }));
                                    w.objs[i as usize].store(o, Ordering::Release);
                                    w.s.set(i, unique, BRUSH, o.cast(), 0x1000 as *const u8);
                                    w.handles[i as usize].store(h(i, unique), Ordering::Release);
                                    w.created.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            1 | 2 => {
                                // select: pin + reference, read, unpin (a DC holds few
                                // selections: the oldest is released first)
                                if selected.len() >= 2 {
                                    let old = selected.remove(0);
                                    if w.s.dec(old) == Put::RunDelete {
                                        delete(&w, old);
                                    }
                                }
                                let hh = w.handles[slot as usize].load(Ordering::Acquire);
                                if let Some((p, t)) = w.s.pin(hh, BRUSH as u32, true) {
                                    assert_eq!(t, BRUSH);
                                    // SAFETY: pinned: not freed (the poison check proves it)
                                    let o = unsafe { &*p.cast::<Obj>() };
                                    still_alive(o);
                                    assert_eq!(o.index, hh & 0xffff);
                                    if w.s.unpin(hh) == Put::RunDelete {
                                        delete(&w, hh);
                                    }
                                    selected.push(hh);
                                }
                            }
                            3 => {
                                // deselect
                                if let Some(hh) = selected.pop()
                                    && w.s.dec(hh) == Put::RunDelete
                                {
                                    delete(&w, hh);
                                }
                            }
                            4 | 5 => {
                                // GetObject: pin, read, unpin
                                let hh = w.handles[slot as usize].load(Ordering::Acquire);
                                if let Some((p, _)) = w.s.pin(hh, BRUSH as u32, false) {
                                    // SAFETY: pinned
                                    let o = unsafe { &*p.cast::<Obj>() };
                                    still_alive(o);
                                    if w.s.unpin(hh) == Put::RunDelete {
                                        delete(&w, hh);
                                    }
                                }
                                let _ = w.s.funcs(hh);
                                let _ = w.s.get(hh);
                            }
                            _ => {
                                // DeleteObject
                                let hh = w.handles[slot as usize].load(Ordering::Acquire);
                                if hh != 0 {
                                    delete(&w, hh);
                                }
                            }
                        }
                    }
                    for hh in selected {
                        if w.s.dec(hh) == Put::RunDelete {
                            delete(&w, hh);
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        // everything still live has no selections and no pins left; deleting it frees it
        for i in 0..N {
            let wd = world.s.w[i as usize].load(Ordering::SeqCst);
            if wd & VALID != 0 {
                assert_eq!(sel(wd), 0, "selection leaked on {i}");
                assert_eq!(pins(wd), 0, "pin leaked on {i}");
                // a delayed delete would have run at the last release
                assert_eq!(wd & DELETED, 0, "delayed delete lost on {i}");
                delete(&world, h(i, (wd & UNIQUE_MASK) as u16));
            }
        }
        let (c, f) = (
            world.created.load(Ordering::SeqCst),
            world.freed.load(Ordering::SeqCst),
        );
        assert!(c > 100, "too few creations: {c}");
        assert_eq!(c, f, "every created object freed exactly once");
    }
}
