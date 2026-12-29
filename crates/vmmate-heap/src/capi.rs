// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! The C ABI the ntdll glue calls (glue/vmmate_heap.h). Each export mirrors one Rtl*Heap export;
//! where Wine reports a status (last error, `HEAP_GENERATE_EXCEPTIONS`), it is returned through
//! `status` (0 = nothing to report) and the C side does the reporting. Booleans are `i32`.

use core::ffi::c_void;

use crate::{heap, os, tcache, walk};

/// # Safety
/// `os` points to a table that lives for the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_init(os: *const os::Os) -> i32 {
    // SAFETY: caller contract.
    match unsafe { os.as_ref() } {
        Some(o) => i32::from(os::init(o)),
        None => 0,
    }
}

/// The TEB offset of the thread-cache slot that `Os::tls` returns (`offsetof(TEB, TlsSlots[i])`),
/// so Windows builds read it from the TEB on the fast path; `teb_tsd` nonzero: aarch64/ARM64EC
/// find the TEB in TSD slot 6 (`WINE_ARM64_TEB_TSD`), not x18.
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_set_teb_slot(off: usize, teb_tsd: i32) {
    os::set_teb_slot(off, teb_tsd != 0);
}

/// The x64 JIT's leaves (tcache::x64, docs/designs/x64-heap-binding.md): their addresses in
/// `out[0]` (alloc) and `out[1]` (free), and their ABI version; 0 (nothing written) where the build
/// has none.
///
/// # Safety
/// `out` points to two writable pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_x64_leaves(out: *mut *const c_void) -> u32 {
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    {
        let (a, f) = tcache::x64::leaves();
        // SAFETY: caller contract.
        unsafe {
            *out = a as *const c_void;
            *out.add(1) = f as *const c_void;
        }
        tcache::x64::ABI_VERSION
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
    {
        let _ = out;
        0
    }
}

#[inline]
fn st(status: *mut u32, v: u32) {
    if !status.is_null() {
        // SAFETY: the caller's out pointer.
        unsafe { *status = v };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_create(
    flags: u32,
    addr: *mut c_void,
    total: usize,
    commit: usize,
    global_flags: u32,
) -> *mut c_void {
    heap::create(flags, addr.cast(), total, commit, global_flags).cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_is_ours(h: *mut c_void) -> i32 {
    i32::from(heap::is_ours(h.cast()))
}

/// The heap's effective flags (0 for a handle that is not ours).
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_flags(h: *mut c_void) -> u32 {
    heap::heap_ref(h.cast()).map_or(0, |hp| hp.win.flags)
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_process_heap() -> *mut c_void {
    heap::process_heap().cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_destroy(h: *mut c_void) -> *mut c_void {
    heap::destroy(h.cast()).cast()
}

/// # Safety
/// `status` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_alloc(
    h: *mut c_void,
    flags: u32,
    size: usize,
    status: *mut u32,
) -> *mut c_void {
    match heap::alloc(h.cast(), flags, size) {
        Ok(p) => {
            st(status, 0);
            p.cast()
        }
        Err(s) => {
            st(status, s);
            core::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_free(h: *mut c_void, flags: u32, p: *mut c_void) -> u32 {
    if p.is_null() {
        return 0;
    }
    heap::free(h.cast(), flags, p.cast())
}

/// # Safety
/// `status` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_realloc(
    h: *mut c_void,
    flags: u32,
    p: *mut c_void,
    size: usize,
    status: *mut u32,
) -> *mut c_void {
    // SAFETY: the caller owns the block during the call (RtlReAllocateHeap's contract).
    match unsafe { heap::realloc(h.cast(), flags, p.cast(), size) } {
        Ok(q) => {
            st(status, 0);
            q.cast()
        }
        Err(s) => {
            st(status, s);
            core::ptr::null_mut()
        }
    }
}

/// # Safety
/// `status` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_size(
    h: *mut c_void,
    flags: u32,
    p: *const c_void,
    status: *mut u32,
) -> usize {
    match heap::size(h.cast(), flags, p.cast()) {
        Ok(s) => {
            st(status, 0);
            s
        }
        Err(s) => {
            st(status, s);
            usize::MAX
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_validate(h: *mut c_void, flags: u32, p: *const c_void) -> i32 {
    i32::from(heap::validate(h.cast(), flags, p.cast()))
}

/// # Safety
/// `entry` is null or points to a writable `struct rtl_heap_entry`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_walk(h: *mut c_void, entry: *mut c_void) -> u32 {
    // SAFETY: caller contract.
    unsafe { walk::walk(h.cast(), entry.cast()) }
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_lock(h: *mut c_void) -> i32 {
    i32::from(heap::lock(h.cast()))
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_unlock(h: *mut c_void) -> i32 {
    i32::from(heap::unlock(h.cast()))
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_compact(h: *mut c_void, flags: u32) -> usize {
    heap::compact(h.cast(), flags)
}

/// # Safety
/// `info` holds `size_in` writable bytes; `size_out` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_query_info(
    h: *mut c_void,
    class: u32,
    info: *mut c_void,
    size_in: usize,
    size_out: *mut usize,
) -> u32 {
    // SAFETY: caller contract.
    unsafe { heap::query_info(h.cast(), class, info.cast(), size_in, size_out) }
}

/// # Safety
/// `info` holds `size` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_set_info(
    h: *mut c_void,
    class: u32,
    info: *const c_void,
    size: usize,
) -> u32 {
    // SAFETY: caller contract.
    unsafe { heap::set_info(h.cast(), class, info.cast(), size) }
}

/// # Safety
/// `uv` and `uf` are writable; `status` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_get_user_info(
    h: *mut c_void,
    flags: u32,
    p: *const c_void,
    uv: *mut *mut c_void,
    uf: *mut u32,
    status: *mut u32,
) -> i32 {
    if uv.is_null() || uf.is_null() {
        st(status, crate::STATUS_INVALID_PARAMETER);
        return 0;
    }
    // SAFETY: caller contract.
    let mut v = unsafe { *uv } as usize;
    let mut f = 0;
    let (ok, s) = heap::get_user_info(h.cast(), flags, p.cast(), &mut v, &mut f);
    // SAFETY: caller contract.
    unsafe {
        *uv = v as *mut c_void;
        *uf = f;
    }
    st(status, s);
    i32::from(ok)
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_set_user_value(
    h: *mut c_void,
    flags: u32,
    p: *mut c_void,
    uv: *mut c_void,
) -> i32 {
    i32::from(heap::set_user_value(h.cast(), flags, p.cast(), uv as usize))
}

/// # Safety
/// `status` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_set_user_flags(
    h: *mut c_void,
    flags: u32,
    p: *mut c_void,
    clear: u32,
    set: u32,
    status: *mut u32,
) -> i32 {
    let (ok, s) = heap::set_user_flags(h.cast(), flags, p.cast(), clear, set);
    st(status, s);
    i32::from(ok)
}

/// # Safety
/// `heaps` holds `count` writable entries (or `count` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_process_heaps(count: u32, heaps: *mut *mut c_void) -> u32 {
    let out: &mut [*mut u8] = if heaps.is_null() || count == 0 {
        &mut []
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts_mut(heaps.cast(), count as usize) }
    };
    heap::process_heaps(out) as u32
}

/// J3: `VMMATE_HEAP_LCACHE=0` (on: nonzero, the default) keeps no released large
/// region for reuse from now on.
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_set_lcache(on: i32) {
    crate::lcache::set_on(on != 0);
}

/// J3: the large-region cache's counters into `out[0..4]`: reuses, misses, regions released by
/// the cache, bytes held now.
///
/// # Safety
/// `out` is valid for 4 writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_heap_lcache_stats(out: *mut usize) {
    // SAFETY: caller contract.
    unsafe {
        out.cast::<[usize; 4]>()
            .write_unaligned(crate::lcache::stats())
    };
}

#[unsafe(no_mangle)]
pub extern "C" fn vmmate_heap_thread_detach() {
    tcache::thread_detach();
}
