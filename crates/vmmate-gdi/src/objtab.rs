// Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The DC table (phase 2 of `docs/designs/wine-exit.md` §9 "WX-4 GDI engine"): a
//! lock-free `get_dc_ptr` for win32u.
//!
//! Wine's win32u looks every DC up under one process-wide mutex (`gdi_lock`): `get_dc_ptr` =
//! lock, find the handle in the shared handle table, check the type, take the DC's thread
//! reference (a compare-and-swap), unlock. It is win32u's hottest GDI function (the WX-4 census:
//! `get_dc_ptr` 5.6 % of win32u's own CPU, `get_any_obj_ptr` 2.4 %, plus the mutex itself in
//! libsystem), because nearly every `NtGdi*` call and every window paint starts with it.
//!
//! This module keeps a shadow of the handle table for DCs only, one atomic word per handle
//! index, and serves `get_dc_ptr` without the lock:
//!
//! - **Type-stable DC memory.** DCs that `alloc_dc_ptr` creates come from [`vmmate_gdi_dc_alloc`],
//!   a pool of fixed slots that is never returned to the system. A slot that holds no DC has
//!   its reference count at [`DEAD`] (no thread can take it), so a stale lookup that lands on a
//!   freed or reused slot touches valid memory and fails its compare-and-swap.
//! - **The shadow word** (`valid | slot << 32 | ext_type << 16 | unique`) is written only by
//!   win32u's `alloc_gdi_handle` / `free_gdi_handle` under `gdi_lock` ([`vmmate_gdi_handle_set`]
//!   with release ordering after the DC is fully built and holds its creator's reference;
//!   [`vmmate_gdi_handle_clear`] before the DC can be freed). One word, so a reader never sees
//!   a slot of one object with the unique of another.
//! - **The fast path** ([`vmmate_gdi_get_dc`]): load the word, check validity, type (DC, memory
//!   DC, enhanced-metafile DC) and the handle's high word, then take the reference exactly as
//!   Wine does (0 -> 1 by compare-and-swap and become the owner thread, or +1 when this thread
//!   already owns it), then load the word again: unchanged, the reference was taken on the DC
//!   the handle names; changed, it is given back and Wine's path decides. A DC with
//!   `attr->disabled` is given back too. Every failure returns NULL and win32u runs its own
//!   `get_dc_ptr` (errors, busy DCs owned by another thread, DCs this table does not know).
//!
//! Why the reference protects the DC: win32u frees a DC only in `DC_DeleteObject`, after its own
//! `get_dc_ptr` took the reference and saw it at exactly 1. A fast-path reference taken first
//! makes that deletion fail as busy, as a concurrent Wine `get_dc_ptr` would; one attempted
//! after the deleter's fails (the count is 1 and the deleter is the owner). The only new
//! behaviour is transient: a lookup racing a delete-and-reuse of the same slot can hold the new
//! DC's count for a few instructions before giving it back, so its owner could see it busy for
//! that long (Wine's own lookup has the equivalent window on the handle's generation wrap).
//!
//! Opt-in with `VMMATE_GDI_DC=1` (engine/patches/0217: win32u's `vmm_gdi_init` hands this
//! module the DC layout and installs the hooks only when [`vmmate_gdi_objtab_v1`] accepts it).

use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

/// A pool slot's reference count while it holds no DC (never 0, never a real count).
pub const DEAD: u32 = 0x4000_0000;

const VALID: u64 = 1 << 63;

/// win32u's DC handle types (`NTGDI_OBJ_DC`, `_ENHMETADC`, `_MEMDC` >> 16).
const DC_TYPES: [u8; 3] = [0x01, 0x21, 0x41];

/// The layout win32u passes (`struct vmm_objtab_layout`, all `unsigned int`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    /// `sizeof(struct vmm_objtab_layout)`
    pub size: u32,
    /// `GDI_MAX_HANDLE_COUNT`
    pub max_handles: u32,
    /// `sizeof(DC)`
    pub dc_size: u32,
    /// `offsetof(DC, refcount)` (LONG)
    pub refcount_off: u32,
    /// `offsetof(DC, thread)` (DWORD)
    pub thread_off: u32,
    /// `offsetof(DC, attr)` (DC_ATTR *)
    pub attr_off: u32,
    /// `offsetof(DC_ATTR, disabled)` (LONG)
    pub disabled_off: u32,
}

impl Layout {
    fn valid(&self) -> bool {
        let fits4 = |off: u32| off.is_multiple_of(4) && off as u64 + 4 <= self.dc_size as u64;
        self.size as usize == size_of::<Layout>()
            && self.max_handles > 0
            && self.max_handles <= 1 << 20
            && self.dc_size >= 16
            && self.dc_size <= 1 << 16
            && fits4(self.refcount_off)
            && fits4(self.thread_off)
            && self.attr_off.is_multiple_of(8)
            && self.attr_off as u64 + 8 <= self.dc_size as u64
            && self.disabled_off.is_multiple_of(4)
            && self.disabled_off < 4096
            // the free list's link (the slot's first 8 bytes) must not overlap the count
            && self.refcount_off >= 8
            && self.refcount_off != self.thread_off
            // nor the attr pointer, which lookups read without a reference; and the count is not
            // inside the attr pointer (dc_alloc zeroes both apart)
            && self.attr_off >= 8
            && (self.refcount_off + 4 <= self.attr_off || self.refcount_off >= self.attr_off + 8)
            // nor the owner thread, which get_dc stores into live DCs (GZ1 fuzz find: a thread
            // field inside the attr pointer made the next lookup follow a pointer half made of a
            // thread id)
            && (self.thread_off + 4 <= self.attr_off || self.thread_off >= self.attr_off + 8)
    }
}

/// The table: the shadow words, the pool and its free list.
pub struct ObjTab {
    layout: Layout,
    shadow: Box<[AtomicU64]>,
    base: *mut u8,
    stride: usize,
    cap: u32,
    pool: Mutex<PoolState>,
    /// Every object's reference counts and pins ([`crate::objstate`]).
    pub objs: crate::objstate::ObjState,
}

// SAFETY: `base` is a process-lifetime allocation only touched through atomics (the counts) or
// by the pool's owner under `pool` / by win32u's DC owner thread.
unsafe impl Send for ObjTab {}
// SAFETY: as above.
unsafe impl Sync for ObjTab {}

struct PoolState {
    /// Next never-used slot.
    next_unused: u32,
    /// Free list head (slot index + 1; 0 = empty); links live in the slots' first 4 bytes.
    free_head: u32,
    live: u32,
}

impl ObjTab {
    /// A table for `layout` with room for `cap` pooled DCs. None if the layout is refused or
    /// the memory cannot be had.
    pub fn new(layout: Layout, cap: u32) -> Option<ObjTab> {
        if !layout.valid() || cap == 0 || cap >= 1 << 30 {
            return None;
        }
        let stride = (layout.dc_size as usize).next_multiple_of(16);
        let bytes = stride.checked_mul(cap as usize)?;
        // Both tables come from calloc (align <= 16: std's System allocator then calls calloc,
        // which for large sizes maps fresh zero pages, committed only when touched; a larger
        // alignment makes std memset the whole block, measured +52 MB footprint per environment).
        let base = calloc_zeroed(bytes)?;
        let shadow_bytes = (layout.max_handles as usize).checked_mul(size_of::<AtomicU64>())?;
        let shadow_ptr = calloc_zeroed(shadow_bytes)?.cast::<AtomicU64>();
        // SAFETY: `shadow_ptr` is a zeroed allocation of `max_handles` AtomicU64 (all-zero is a
        // valid AtomicU64) from the global allocator with exactly the slice's layout, so the Box
        // owns it as if it had allocated it.
        let shadow = unsafe {
            Box::from_raw(core::ptr::slice_from_raw_parts_mut(
                shadow_ptr,
                layout.max_handles as usize,
            ))
        };
        Some(ObjTab {
            layout,
            shadow,
            base,
            stride,
            cap,
            pool: Mutex::new(PoolState {
                next_unused: 0,
                free_head: 0,
                live: 0,
            }),
            objs: crate::objstate::ObjState::new(layout.max_handles)?,
        })
    }

    fn slot_ptr(&self, slot: u32) -> *mut u8 {
        debug_assert!(slot < self.cap);
        // SAFETY: callers pass slot < cap, so the offset stays inside the allocation.
        unsafe { self.base.add(slot as usize * self.stride) }
    }

    fn slot_of(&self, p: *const u8) -> Option<u32> {
        let off = (p as usize).checked_sub(self.base as usize)?;
        if off % self.stride != 0 {
            return None;
        }
        let slot = off / self.stride;
        (slot < self.cap as usize).then_some(slot as u32)
    }

    fn u32_at(&self, dc: *mut u8, off: u32) -> &AtomicU32 {
        // SAFETY: `dc` is a slot of this pool (type-stable, aligned to 16) and `off` a 4-aligned
        // offset inside it (Layout::valid); win32u's plain accesses to the same field are word
        // sized and aligned like these.
        unsafe { AtomicU32::from_ptr(dc.add(off as usize).cast()) }
    }

    fn refcount(&self, dc: *mut u8) -> &AtomicU32 {
        self.u32_at(dc, self.layout.refcount_off)
    }

    fn thread(&self, dc: *mut u8) -> &AtomicU32 {
        self.u32_at(dc, self.layout.thread_off)
    }

    fn attr_word(&self, dc: *mut u8) -> &AtomicPtr<u8> {
        // SAFETY: `attr_off` is 8-aligned and inside the slot (Layout::valid); slots are aligned
        // to 16; win32u's accesses to `dc->attr` are aligned pointer loads and stores.
        unsafe { AtomicPtr::from_ptr(dc.add(self.layout.attr_off as usize).cast()) }
    }

    /// `dc->attr->disabled != 0`. Safe without a reference: the attr word of a pool slot only
    /// ever holds null or a pointer into win32u's dc_attr buckets, which are never freed (a
    /// stale reader may see another DC's flag; the caller re-checks under its reference).
    fn dc_disabled(&self, dc: *mut u8) -> bool {
        let attr = self.attr_word(dc).load(Ordering::Relaxed);
        // SAFETY: see above; `disabled` is a LONG inside the DC_ATTR (disabled_off < 4096 and
        // 4-aligned).
        !attr.is_null()
            && unsafe {
                AtomicU32::from_ptr(attr.add(self.layout.disabled_off as usize).cast())
                    .load(Ordering::Relaxed)
            } != 0
    }

    /// A zeroed DC slot whose reference count is still [`DEAD`] (the caller sets it to 1 before
    /// the DC gets a handle), or null when the pool is full.
    pub fn dc_alloc(&self) -> *mut u8 {
        let mut st = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let slot = if st.free_head != 0 {
            let s = st.free_head - 1;
            // SAFETY: a free slot's first 4 bytes hold the next link (written by dc_free).
            st.free_head = unsafe { self.slot_ptr(s).cast::<u32>().read() };
            s
        } else if st.next_unused < self.cap {
            st.next_unused += 1;
            st.next_unused - 1
        } else {
            return core::ptr::null_mut();
        };
        st.live += 1;
        drop(st);
        let p = self.slot_ptr(slot);
        // a never-used slot is all zero: mark it dead first (a stale reader must never see 0)
        self.refcount(p).store(DEAD, Ordering::Relaxed);
        // the attr pointer is read by stale lookups without a reference: clear it with one
        // single-copy-atomic store (win32u's own store of it is one aligned 8-byte store too), so
        // a reader sees either a dc_attr bucket pointer (never freed) or null, never a mix
        self.attr_word(p)
            .store(core::ptr::null_mut(), Ordering::Relaxed);
        let rc = self.layout.refcount_off as usize;
        let at = self.layout.attr_off as usize;
        let mut holes = [(rc, rc + 4), (at, at + 8)];
        holes.sort_unstable();
        let mut from = 0;
        for (lo, hi) in holes.into_iter().chain([(self.stride, self.stride)]) {
            // SAFETY: the slot is ours (off every list) and [from, lo) lies inside it (Layout::
            // valid keeps both holes inside dc_size <= stride and apart); the count stays DEAD
            // until win32u sets 1.
            unsafe { core::ptr::write_bytes(p.add(from), 0, lo - from) };
            from = hi;
        }
        p
    }

    /// Returns `p` to the pool (true) if it is one of its slots, else false (win32u's calloc).
    pub fn dc_free(&self, p: *mut u8) -> bool {
        let Some(slot) = self.slot_of(p) else {
            return false;
        };
        self.thread(p).store(0, Ordering::Relaxed);
        self.refcount(p).store(DEAD, Ordering::Release);
        let mut st = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the slot is ours again; its first 4 bytes become the free-list link.
        unsafe { p.cast::<u32>().write(st.free_head) };
        st.free_head = slot + 1;
        st.live -= 1;
        true
    }

    /// Live pooled DCs (tests, logging).
    pub fn live(&self) -> u32 {
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).live
    }

    /// win32u's `alloc_gdi_handle` (under `gdi_lock`): handle index `index` now names `obj`.
    pub fn handle_set(&self, index: u32, unique: u16, ext_type: u8, obj: *const u8) {
        let Some(w) = self.shadow.get(index as usize) else {
            return;
        };
        let word = match self.slot_of(obj) {
            Some(slot) if DC_TYPES.contains(&ext_type) => {
                VALID | (slot as u64) << 32 | (ext_type as u64) << 16 | unique as u64
            }
            _ => 0,
        };
        w.store(word, Ordering::Release);
    }

    /// win32u's `free_gdi_handle` (under `gdi_lock`, before the object is freed).
    pub fn handle_clear(&self, index: u32) {
        if let Some(w) = self.shadow.get(index as usize) {
            w.store(0, Ordering::Release);
        }
        // and the object state: waits for the object's pins to drain
        self.objs.clear(index);
    }

    /// The lock-free `get_dc_ptr`: the DC with this thread's reference taken, or null (Wine's
    /// path decides).
    pub fn get_dc(&self, handle: u32, tid: u32) -> *mut u8 {
        self.get_dc_with(handle, tid, || {})
    }

    /// [`ObjTab::get_dc`] with `between` run after the shadow word is read and before the
    /// reference is taken (tests: the race window, deterministically).
    #[inline(always)]
    fn get_dc_with(&self, handle: u32, tid: u32, between: impl FnOnce()) -> *mut u8 {
        let Some(w) = self.shadow.get((handle & 0xffff) as usize) else {
            return core::ptr::null_mut();
        };
        let word = w.load(Ordering::Acquire);
        if word & VALID == 0 {
            return core::ptr::null_mut();
        }
        let hi = handle >> 16;
        if hi != 0 && hi != word as u32 & 0xffff {
            return core::ptr::null_mut();
        }
        let slot = (word >> 32) as u32 & 0x3fff_ffff;
        if slot >= self.cap {
            return core::ptr::null_mut();
        }
        let dc = self.slot_ptr(slot);
        let rc = self.refcount(dc);
        let thread = self.thread(dc);
        between();
        // Wine checks `disabled` before it takes the reference: a disabled DC is never
        // referenced, not even briefly
        if self.dc_disabled(dc) {
            return core::ptr::null_mut();
        }
        let cur = rc.load(Ordering::Relaxed);
        let first = if cur == 0 {
            // still the DC the handle names? (narrows the window in which a stale reader holds a
            // freed-and-reused slot's first reference; the re-check below closes it)
            if w.load(Ordering::Acquire) != word {
                return core::ptr::null_mut();
            }
            if rc
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                return core::ptr::null_mut();
            }
            // the reference is ours; is it still the DC the handle names?
            if w.load(Ordering::Acquire) != word {
                rc.fetch_sub(1, Ordering::Release);
                return core::ptr::null_mut();
            }
            thread.store(tid, Ordering::Relaxed);
            true
        } else if cur < DEAD && tid != 0 && thread.load(Ordering::Relaxed) == tid {
            // this thread owns it (holds a reference): nobody else can free it or change the count
            // to 0, so the handle still names it
            rc.fetch_add(1, Ordering::Relaxed);
            false
        } else {
            return core::ptr::null_mut();
        };
        // and again under the reference (the DC is live now, so this is its own flag)
        if self.dc_disabled(dc) {
            // give it back exactly as release_dc_ptr does
            if first {
                thread.store(0, Ordering::Relaxed);
            }
            rc.fetch_sub(1, Ordering::Release);
            return core::ptr::null_mut();
        }
        dc
    }
}

/// The process's table is never dropped (a leaked Box, DCs live in its pool until exit); tables
/// that tests and the fuzz body build give their pool back.
impl Drop for ObjTab {
    fn drop(&mut self) {
        // SAFETY: `base` is the calloc_zeroed(stride * cap) allocation (align 8) made by new, freed
        // only here; no DC of a dropped table is used again.
        unsafe {
            std::alloc::dealloc(
                self.base,
                std::alloc::Layout::from_size_align_unchecked(self.stride * self.cap as usize, 8),
            )
        };
    }
}

/// `bytes` (> 0) zeroed bytes aligned to 16 (an `AtomicU64` slice's layout when `bytes` is a
/// multiple of 8), from the global allocator's calloc path; never freed by this module except
/// through a Box that owns it.
pub(crate) fn calloc_zeroed(bytes: usize) -> Option<*mut u8> {
    let lay = std::alloc::Layout::from_size_align(bytes, 8).ok()?;
    if bytes == 0 {
        return None;
    }
    // SAFETY: non-zero size. Align 8 (<= the platform's minimum malloc alignment of 16) is what
    // makes std use calloc rather than an aligned allocation plus memset.
    let p = unsafe { std::alloc::alloc_zeroed(lay) };
    (!p.is_null()).then_some(p)
}

static TABLE: AtomicPtr<ObjTab> = AtomicPtr::new(core::ptr::null_mut());

pub(crate) fn table_ref() -> Option<&'static ObjTab> {
    table()
}

fn table() -> Option<&'static ObjTab> {
    // SAFETY: set once by vmmate_gdi_objtab_v1 to a leaked Box, never freed.
    unsafe { TABLE.load(Ordering::Acquire).as_ref() }
}

/// win32u's `vmm_gdi_init` with `VMMATE_GDI_DC=1`: the DC layout. 0 accepted (the hooks may
/// be installed), -1 a refused layout, -2 no memory, -3 already initialised.
///
/// # Safety
/// `layout` points at a `struct vmm_objtab_layout`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_gdi_objtab_v1(layout: *const Layout) -> i32 {
    if layout.is_null() {
        return -1;
    }
    // SAFETY: the function's contract; the size field is checked before the rest is trusted.
    let size = unsafe { layout.cast::<u32>().read() };
    if size as usize != size_of::<Layout>() {
        return -1;
    }
    // SAFETY: as above.
    let layout = unsafe { layout.read() };
    if !layout.valid() {
        return -1;
    }
    if !TABLE.load(Ordering::Acquire).is_null() {
        return -3;
    }
    let Some(t) = ObjTab::new(layout, layout.max_handles) else {
        return -2;
    };
    let p = Box::into_raw(Box::new(t));
    if TABLE
        .compare_exchange(
            core::ptr::null_mut(),
            p,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return -3; // (the loser's table leaks: init runs once per process)
    }
    if std::env::var("VMMATE_GDI_LOG").is_ok_and(|v| v == "1") {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "vmmate-gdi: DC table on (sizeof(DC) {}, {} slots)",
            layout.dc_size,
            layout.max_handles
        );
    }
    0
}

/// `get_dc_ptr`'s fast path (see the module docs).
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_get_dc(handle: u32, tid: u32) -> *mut u8 {
    match table() {
        Some(t) => t.get_dc(handle, tid),
        None => core::ptr::null_mut(),
    }
}

/// `alloc_gdi_handle` (under `gdi_lock`).
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_handle_set(index: u32, unique: u16, ext_type: u8, obj: *const u8) {
    if let Some(t) = table() {
        t.handle_set(index, unique, ext_type, obj)
    }
}

/// `free_gdi_handle` (under `gdi_lock`).
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_handle_clear(index: u32) {
    if let Some(t) = table() {
        t.handle_clear(index)
    }
}

/// `alloc_dc_ptr`'s calloc: a zeroed pool slot (count [`DEAD`] until win32u sets 1), or null.
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_dc_alloc() -> *mut u8 {
    match table() {
        Some(t) => t.dc_alloc(),
        None => core::ptr::null_mut(),
    }
}

/// `free_dc_state`'s free: 1 if `p` was a pool slot (now free), 0 if win32u must free() it.
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_gdi_dc_free(p: *mut u8) -> i32 {
    match table() {
        Some(t) => t.dc_free(p) as i32,
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DC shaped like win32u's for these tests: refcount at 0x3c, thread at 0x38, attr at 0x48.
    pub(crate) const LAYOUT: Layout = Layout {
        size: size_of::<Layout>() as u32,
        max_handles: 256,
        dc_size: 0x60,
        refcount_off: 0x3c,
        thread_off: 0x38,
        attr_off: 0x48,
        disabled_off: 4,
    };

    fn new_dc(t: &ObjTab, attr: *const [u32; 2], tid: u32) -> *mut u8 {
        let p = t.dc_alloc();
        assert!(!p.is_null());
        assert_eq!(t.refcount(p).load(Ordering::Relaxed), DEAD);
        // SAFETY: a slot of the pool, as win32u's alloc_dc_ptr fills it
        unsafe { p.add(0x48).cast::<*const [u32; 2]>().write(attr) };
        t.thread(p).store(tid, Ordering::Relaxed);
        t.refcount(p).store(1, Ordering::Relaxed);
        p
    }

    fn release(t: &ObjTab, dc: *mut u8, tid: u32) {
        t.thread(dc).store(0, Ordering::Relaxed);
        if t.refcount(dc).fetch_sub(1, Ordering::AcqRel) - 1 != 0 {
            t.thread(dc).store(tid, Ordering::Relaxed);
        }
    }

    #[test]
    fn layout_checks() {
        assert!(LAYOUT.valid());
        assert!(!Layout { size: 4, ..LAYOUT }.valid());
        assert!(
            !Layout {
                refcount_off: 0x5e,
                ..LAYOUT
            }
            .valid()
        );
        assert!(
            !Layout {
                refcount_off: 4,
                ..LAYOUT
            }
            .valid()
        );
        assert!(
            !Layout {
                attr_off: 0x5c,
                ..LAYOUT
            }
            .valid()
        );
        assert!(
            !Layout {
                attr_off: 0,
                ..LAYOUT
            }
            .valid()
        );
        assert!(
            !Layout {
                refcount_off: 0x4c,
                ..LAYOUT
            }
            .valid()
        );
        // the owner thread inside the attr pointer (attr at 0x48): either half
        for thread_off in [0x48, 0x4c] {
            assert!(
                !Layout {
                    thread_off,
                    ..LAYOUT
                }
                .valid(),
                "thread_off {thread_off:#x}"
            );
        }
        assert!(
            Layout {
                thread_off: 0x50,
                ..LAYOUT
            }
            .valid()
        );
        assert!(ObjTab::new(LAYOUT, 0).is_none());
    }

    #[test]
    fn lookup_reference_and_release() {
        let t = ObjTab::new(LAYOUT, 8).unwrap();
        let attr = [0u32; 2];
        let dc = new_dc(&t, &attr, 7);
        t.handle_set(5, 0x0301, 0x01, dc);
        // owned by its creator: another thread falls back, the creator nests
        assert!(t.get_dc(0x0301_0005, 9).is_null());
        assert_eq!(t.get_dc(0x0301_0005, 7), dc);
        assert_eq!(t.refcount(dc).load(Ordering::Relaxed), 2);
        release(&t, dc, 7);
        release(&t, dc, 7);
        // free: any thread takes it; low-word-only handles too; a wrong unique does not
        assert_eq!(t.get_dc(0x0000_0005, 9), dc);
        assert_eq!(t.thread(dc).load(Ordering::Relaxed), 9);
        release(&t, dc, 9);
        assert!(t.get_dc(0x0401_0005, 9).is_null());
        assert!(t.get_dc(0x0301_0006, 9).is_null());
        assert_eq!(t.refcount(dc).load(Ordering::Relaxed), 0);
        // a disabled DC is given back untouched
        let attr_off = [0u32, 1];
        // SAFETY: a slot of the pool
        unsafe { dc.add(0x48).cast::<*const [u32; 2]>().write(&attr_off) };
        assert!(t.get_dc(0x0301_0005, 9).is_null());
        assert_eq!(t.refcount(dc).load(Ordering::Relaxed), 0);
        assert_eq!(t.thread(dc).load(Ordering::Relaxed), 0);
        // non-DC types and foreign memory are never tracked
        t.handle_set(6, 0x0010, 0x10, dc);
        assert!(t.get_dc(6, 9).is_null());
        let foreign = [0u8; 0x60];
        t.handle_set(7, 0x0101, 0x01, foreign.as_ptr());
        assert!(t.get_dc(7, 9).is_null());
        // cleared, then freed: dead, no lookup succeeds
        t.handle_clear(5);
        assert!(t.get_dc(5, 9).is_null());
        assert!(t.dc_free(dc));
        assert!(!t.dc_free(foreign.as_ptr() as *mut u8));
        assert_eq!(t.refcount(dc).load(Ordering::Relaxed), DEAD);
        assert_eq!(t.live(), 0);
    }

    #[test]
    fn disabled_dc_is_never_referenced() {
        let t = ObjTab::new(LAYOUT, 8).unwrap();
        let attr = [0u32, 1];
        let dc = new_dc(&t, &attr, 7);
        t.handle_set(4, 0x0201, 0x01, dc);
        // held by its creator: the creator's nested lookup leaves the count alone (Wine checks
        // `disabled` before it touches the reference)
        assert!(t.get_dc(0x0201_0004, 7).is_null());
        assert_eq!(t.refcount(dc).load(Ordering::Relaxed), 1);
        assert_eq!(t.thread(dc).load(Ordering::Relaxed), 7);
        release(&t, dc, 7);
        // free: no thread takes it, the count stays 0 and no owner is recorded
        assert!(t.get_dc(0x0201_0004, 9).is_null());
        assert_eq!(t.refcount(dc).load(Ordering::Relaxed), 0);
        assert_eq!(t.thread(dc).load(Ordering::Relaxed), 0);
        // disabled in the race window (after the shadow read, before the reference)
        let live = core::cell::UnsafeCell::new([0u32, 0]);
        // SAFETY: a slot of the pool
        unsafe { dc.add(0x48).cast::<*const [u32; 2]>().write(live.get()) };
        assert_eq!(t.get_dc(0x0201_0004, 9), dc);
        release(&t, dc, 9);
        let got = t.get_dc_with(0x0201_0004, 9, || {
            // SAFETY: the test's own attr, no reference held to it elsewhere
            unsafe { (*live.get())[1] = 1 };
        });
        assert!(got.is_null());
        assert_eq!(t.refcount(dc).load(Ordering::Relaxed), 0);
        assert_eq!(t.thread(dc).load(Ordering::Relaxed), 0);
        // the attr word is cleared by a reuse
        t.handle_clear(4);
        assert!(t.dc_free(dc));
        let again = t.dc_alloc();
        assert_eq!(again, dc);
        assert!(t.attr_word(again).load(Ordering::Relaxed).is_null());
    }

    #[test]
    fn pool_reuses_slots_and_runs_out() {
        let t = ObjTab::new(LAYOUT, 3).unwrap();
        let attr = [0u32; 2];
        let a = new_dc(&t, &attr, 1);
        let b = new_dc(&t, &attr, 1);
        let c = new_dc(&t, &attr, 1);
        assert!(t.dc_alloc().is_null());
        // SAFETY: a slot of the pool
        unsafe { b.add(0x20).write(0xaa) };
        assert!(t.dc_free(b));
        let d = t.dc_alloc();
        assert_eq!(d, b);
        // zeroed again but the count, which stays dead until the owner sets it
        // SAFETY: a slot of the pool
        assert_eq!(unsafe { d.read() }, 0);
        // SAFETY: a slot of the pool
        assert_eq!(unsafe { d.add(0x20).read() }, 0);
        assert_eq!(t.refcount(d).load(Ordering::Relaxed), DEAD);
        assert_eq!(t.live(), 3);
        for p in [a, c, d] {
            assert!(t.dc_free(p));
        }
    }

    /// The race the second load of the shadow word closes: the DC is deleted, its slot reused
    /// by a new DC under another handle, and that DC released, all between the lookup's first
    /// load and its compare-and-swap. The swap succeeds on the new DC; the lookup must give it
    /// back untouched and fall back to Wine.
    #[test]
    fn reused_slot_between_load_and_swap() {
        let t = ObjTab::new(LAYOUT, 4).unwrap();
        let attr = [0u32; 2];
        let old = new_dc(&t, &attr, 7);
        t.handle_set(3, 0x0501, 0x01, old);
        release(&t, old, 7);
        let mut new = core::ptr::null_mut();
        let got = t.get_dc_with(0x0501_0003, 9, || {
            t.handle_clear(3);
            assert!(t.dc_free(old));
            new = new_dc(&t, &attr, 7);
            t.handle_set(2, 0x0601, 0x01, new);
            release(&t, new, 7);
        });
        assert_eq!(new, old, "the slot was reused");
        assert!(got.is_null());
        assert_eq!(t.refcount(new).load(Ordering::Relaxed), 0);
        assert_eq!(t.thread(new).load(Ordering::Relaxed), 0);
        // and the dead slot: a lookup that read the word before the free fails the swap
        t.handle_clear(2);
        let got = t.get_dc_with(0x0601_0002 & 0xffff, 9, || {});
        assert!(got.is_null());
        t.handle_set(2, 0x0601, 0x01, new);
        let got = t.get_dc_with(0x0601_0002, 9, || {
            t.handle_clear(2);
            assert!(t.dc_free(new));
        });
        assert!(got.is_null());
        assert_eq!(t.refcount(new).load(Ordering::Relaxed), DEAD);
    }

    /// `cargo test --release -p vmmate-gdi --lib bench_get_dc -- --ignored --nocapture`: ns per
    /// get_dc_ptr + release_dc_ptr pair, Wine's protocol (pthread mutex, table lookup, type
    /// check, reference swap, unlock) against the lock-free one, single thread.
    #[test]
    #[ignore]
    fn bench_get_dc() {
        let t = ObjTab::new(LAYOUT, 64).unwrap();
        let attr = [0u32; 2];
        let mut handles = Vec::new();
        for i in 0..32u32 {
            let dc = new_dc(&t, &attr, 7);
            t.handle_set(i, 0x0101, 0x01, dc);
            release(&t, dc, 7);
            handles.push(0x0101_0000 | i);
        }
        // Wine's shared table: 24-byte entries {Object, Owner, Unique, Type, Flags, UserPointer}
        let mut shared = vec![[0u64; 3]; 256];
        for (i, h) in handles.iter().enumerate() {
            let dc = t.get_dc(*h, 7);
            release(&t, dc, 7);
            shared[i][0] = dc as u64;
            shared[i][1] = (0x0101u64 << 32) | (1u64 << 48);
        }
        let mut m: libc::pthread_mutex_t = libc::PTHREAD_MUTEX_INITIALIZER;
        let n = 20_000_000u32;
        let wine = |m: &mut libc::pthread_mutex_t| {
            let mut sum = 0usize;
            for k in 0..n {
                let h = handles[(k & 31) as usize];
                // SAFETY: a valid, initialised mutex of this thread
                unsafe { libc::pthread_mutex_lock(m) };
                let e = &shared[(h & 0xffff) as usize];
                let ok = (e[1] >> 48) & 0xff != 0
                    && (h >> 16 == 0 || h >> 16 == (e[1] >> 32) as u32 & 0xffff);
                let ext = (e[1] >> 32) as u8 & 0x7f;
                let dc = e[0] as *mut u8;
                if ok && DC_TYPES.contains(&ext) {
                    let rc = t.refcount(dc);
                    if rc
                        .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        t.thread(dc).store(7, Ordering::Relaxed);
                    }
                    // SAFETY: as above
                    unsafe { libc::pthread_mutex_unlock(m) };
                    sum += dc as usize;
                    release(&t, dc, 7);
                } else {
                    // SAFETY: as above
                    unsafe { libc::pthread_mutex_unlock(m) };
                }
            }
            sum
        };
        let fast = || {
            let mut sum = 0usize;
            for k in 0..n {
                let dc = t.get_dc(handles[(k & 31) as usize], 7);
                sum += dc as usize;
                release(&t, dc, 7);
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
            println!(
                "round {round}: Wine protocol {tw:.2} ns, lock-free {tf:.2} ns per get+release"
            );
        }
    }

    /// The pool and the shadow are reserved, not committed: a full-size table (win32u's 65536
    /// handles, a 400-byte DC) must not grow the process footprint by its 26 MB (an aligned
    /// allocation plus memset did: +52 MB per environment in compat-v1).
    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn full_table_is_not_committed() {
        #[cfg(target_os = "macos")]
        fn footprint() -> u64 {
            // SAFETY: a zeroed rusage_info_v2 filled by the kernel for this process
            unsafe {
                let mut ri: libc::rusage_info_v2 = core::mem::zeroed();
                let r = libc::proc_pid_rusage(
                    libc::getpid(),
                    libc::RUSAGE_INFO_V2,
                    (&raw mut ri).cast(),
                );
                assert_eq!(r, 0);
                ri.ri_phys_footprint
            }
        }
        /// Resident bytes (/proc/self/statm's second field, in pages).
        #[cfg(target_os = "linux")]
        fn footprint() -> u64 {
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            let pages: u64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
            // SAFETY: sysconf has no preconditions
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            pages * u64::try_from(page).unwrap()
        }
        // the footprint is process-wide and other tests run in parallel: the least growth of three
        // tries stands, since a committed table (26 MB) grows it every time
        let grew = (0..3)
            .map(|_| {
                let before = footprint();
                let t = ObjTab::new(
                    Layout {
                        max_handles: 0x10000,
                        dc_size: 400,
                        ..LAYOUT
                    },
                    0x10000,
                )
                .unwrap();
                let p = t.dc_alloc();
                assert!(!p.is_null());
                let grew = footprint().saturating_sub(before);
                assert!(t.dc_free(p));
                grew
            })
            .min()
            .unwrap();
        assert!(grew < 4 << 20, "a full table committed {grew} bytes");
    }

    /// Writers create, publish, look up, delete (Wine's DC_DeleteObject protocol) and reuse
    /// DCs while readers hammer random handles: every DC a lookup returns must be the one its
    /// handle names (the DC carries its handle), and no count may go wrong.
    #[test]
    fn concurrent_lookup_vs_delete_and_reuse() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        const H: u32 = 16;
        let t = Arc::new(ObjTab::new(LAYOUT, 64).unwrap());
        let gdi_lock = Arc::new(Mutex::new(()));
        let stop = Arc::new(AtomicBool::new(false));
        // readers' hits so far: writers run past `iters` (up to 10 s) until a reader has found a DC,
        // so a starved reader on a small loaded host (4 vCPUs) cannot fail the liveness check
        let seen = Arc::new(AtomicU32::new(0));
        let attr: &'static [u32; 2] = Box::leak(Box::new([0u32; 2]));
        let tag = |dc: *mut u8| -> &AtomicU32 {
            // SAFETY: a pool slot; 0x10 holds the handle the DC was published under
            unsafe { AtomicU32::from_ptr(dc.add(0x10).cast()) }
        };
        let iters = std::env::var("VMMATE_GDI_ITERS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(1)
            * 20_000;
        let mut hs = Vec::new();
        for w in 0..2u32 {
            let (t, gl, seen) = (t.clone(), gdi_lock.clone(), seen.clone());
            hs.push(std::thread::spawn(move || {
                let tid = 100 + w;
                let mut generation = [0u16; H as usize];
                let t0 = std::time::Instant::now();
                let mut i = 0u32;
                while i < iters
                    || (seen.load(Ordering::Relaxed) == 0 && t0.elapsed().as_secs() < 10)
                {
                    i = i.wrapping_add(1);
                    let idx = w * H / 2 + i % (H / 2);
                    generation[idx as usize % H as usize] =
                        generation[idx as usize % H as usize] % 0x7f + 1;
                    let unique = (generation[idx as usize % H as usize] << 8) | 0x01;
                    let handle = (unique as u32) << 16 | idx;
                    let dc = new_dc(&t, attr, tid);
                    tag(dc).store(handle, Ordering::Relaxed);
                    {
                        let _g = gl.lock().unwrap();
                        t.handle_set(idx, unique, 0x01, dc);
                    }
                    release(&t, dc, tid);
                    // DC_DeleteObject: take it (retry while a reader holds it), require count 1
                    loop {
                        let p = t.get_dc(handle, tid);
                        if p.is_null() {
                            std::hint::spin_loop();
                            continue;
                        }
                        assert_eq!(p, dc);
                        if t.refcount(p).load(Ordering::Acquire) != 1 {
                            release(&t, p, tid);
                            continue;
                        }
                        break;
                    }
                    {
                        let _g = gl.lock().unwrap();
                        t.handle_clear(idx);
                    }
                    tag(dc).store(0, Ordering::Relaxed);
                    assert!(t.dc_free(dc));
                }
            }));
        }
        let mut readers = Vec::new();
        for r in 0..2u32 {
            let (t, stop, seen) = (t.clone(), stop.clone(), seen.clone());
            readers.push(std::thread::spawn(move || {
                let tid = 200 + r;
                let mut hits = 0u64;
                let mut x = 0x9e37_79b9u32.wrapping_mul(r + 1);
                while !stop.load(Ordering::Relaxed) {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let idx = x % H;
                    let handle = if x & 0x8000_0000 != 0 {
                        idx
                    } else {
                        ((x >> 8) & 0x7f00 | 0x01) << 16 | idx
                    };
                    let p = t.get_dc(handle, tid);
                    if !p.is_null() {
                        let h = tag(p).load(Ordering::Relaxed);
                        assert_eq!(h & 0xffff, idx);
                        if handle >> 16 != 0 {
                            assert_eq!(h, handle);
                        }
                        assert_eq!(t.thread(p).load(Ordering::Relaxed), tid);
                        let c = t.refcount(p).load(Ordering::Relaxed);
                        assert!((1..DEAD).contains(&c));
                        hits += 1;
                        seen.store(1, Ordering::Relaxed);
                        release(&t, p, tid);
                    }
                }
                hits
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let hits: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
        assert!(hits > 0, "readers never found a DC");
        assert_eq!(t.live(), 0);
    }
}
