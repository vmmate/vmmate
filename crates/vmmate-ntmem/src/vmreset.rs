// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! `MEM_RESET` / `DiscardVirtualMemory` and `MEM_RESET_UNDO` on the host (lane
//! patch arm64ec/0072: virtual.c keeps the view lookup and the flag checks and calls in here).
//!
//! Darwin's `MADV_DONTNEED` only deactivates: reset pages stay dirty in `phys_footprint` and the
//! compressor compresses their garbage under pressure (and Metal's budget shrinks with the
//! footprint). `MADV_FREE_REUSABLE`, the pair libmalloc and Chromium's PartitionAlloc use with
//! `MADV_FREE_REUSE`, lets the kernel drop them and takes them out of the footprint; a write before
//! the undo keeps the page, as on Windows. Only private allocations take it (a section's or file's
//! contents are shared and stay), and only on the host pages the range covers whole: the kernel
//! rounds the length up, which would drop a neighbour's data.
//!
//! The undo promises the data is intact, so it succeeds only when, before
//! `MADV_FREE_REUSE` ends the kernel's right to drop them, every host page of the range is present
//! and either still reusable (untouched since the reset, never dropped) or dirty (written after the
//! reset, which Windows keeps). A dropped page is absent, or present again only because something
//! touched it, which left it clean or zero-filled: residency alone cannot tell it from the
//! original. Anything else is `STATUS_CONFLICTING_ADDRESSES`, Windows' "some data may be zeroed";
//! a false "lost" only makes the app regenerate data it still had.

use crate::host;

/// `STATUS_CONFLICTING_ADDRESSES`: `MEM_RESET_UNDO`'s "some of the data may have been zeroed".
pub const STATUS_CONFLICTING_ADDRESSES: u32 = 0xC000_0018;

/// `VM_PAGE_QUERY_PAGE_*` dispositions (mach/vm_statistics.h).
pub const PAGE_PRESENT: i32 = 0x1;
pub const PAGE_DIRTY: i32 = 0x8;
pub const PAGE_REUSABLE: i32 = 0x800;

/// Whether one host page's disposition (before the undo's `MADV_FREE_REUSE`) proves its data
/// intact: present, and still reusable (never dropped) or dirty (written after the reset).
pub fn page_intact(disp: i32) -> bool {
    disp & PAGE_PRESENT != 0 && disp & (PAGE_REUSABLE | PAGE_DIRTY) != 0
}

/// The host pages `[start, end)` that `[base, base+size)` covers whole (`start >= end`: none).
pub fn whole_pages(base: usize, size: usize, host_size: usize) -> (usize, usize) {
    let mask = host_size - 1;
    (
        (base.saturating_add(mask)) & !mask,
        base.saturating_add(size) & !mask,
    )
}

/// The host pages `[start, end)` that `[base, base+size)` touches.
pub fn touched_pages(base: usize, size: usize, host_size: usize) -> (usize, usize) {
    let mask = host_size - 1;
    (
        base & !mask,
        base.saturating_add(size).saturating_add(mask) & !mask,
    )
}

/// MEM_RESET of `[base, base+size)`; `private`: the view is a private allocation.
///
/// # Safety
/// The range is guest memory of one view that the caller owns: its contents may be discarded.
pub unsafe fn reset(base: usize, size: usize, private: bool, host_size: usize) {
    if private && host::REUSABLE {
        let (start, end) = whole_pages(base, size, host_size);
        // SAFETY: the caller's contract; whole host pages inside the range.
        if start < end && !unsafe { host::madvise_reusable(start, end - start) } {
            // SAFETY: as above.
            unsafe { host::madvise_dontneed(start, end - start) };
        }
        return;
    }
    // SAFETY: the caller's contract (the kernel rounds to host pages, as Wine always did).
    unsafe { host::madvise_dontneed(base, size) };
}

/// MEM_RESET_UNDO of `[base, base+size)`: STATUS_SUCCESS when the data is intact (or was never
/// reset: shared contents), otherwise STATUS_CONFLICTING_ADDRESSES.
///
/// # Safety
/// The range is guest memory of one view that the caller owns.
pub unsafe fn reset_undo(base: usize, size: usize, private: bool, host_size: usize) -> u32 {
    if !private {
        return 0;
    }
    if !host::REUSABLE {
        return STATUS_CONFLICTING_ADDRESSES;
    }
    let (start, end) = touched_pages(base, size, host_size);
    let mut disp = [0i32; 64];
    let mut status = 0;
    let mut p = start;
    while p < end && status == 0 {
        let n = ((end - p) / host_size).min(disp.len());
        if !host::page_range_query(p, n * host_size, &mut disp[..n])
            || !disp[..n].iter().all(|&d| page_intact(d))
        {
            status = STATUS_CONFLICTING_ADDRESSES;
        }
        p += n * host_size;
    }
    // SAFETY: the caller's contract; REUSE only ends the kernel's right to drop the pages.
    unsafe { host::madvise_reuse(start, end - start) };
    status
}

/// virtual.c's MEM_RESET (`private` = is_view_valloc; `host_size` = host_page_mask + 1).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_reset(base: usize, size: usize, private: i32, host_size: usize) {
    // SAFETY: virtual.c passes a range of one view under the virtual mutex.
    unsafe { reset(base, size, private != 0, host_size) }
}

/// virtual.c's MEM_RESET_UNDO: the NTSTATUS to return.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_reset_undo(
    base: usize,
    size: usize,
    private: i32,
    host_size: usize,
) -> u32 {
    // SAFETY: virtual.c passes a range of one view under the virtual mutex.
    unsafe { reset_undo(base, size, private != 0, host_size) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_size() -> usize {
        // SAFETY: sysconf has no preconditions.
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
    }

    struct Map(*mut u8, usize);
    impl Map {
        fn new(len: usize) -> Map {
            // SAFETY: an anonymous private mapping.
            let p = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED);
            Map(p.cast(), len)
        }
        fn fill(&self, b: u8) {
            // SAFETY: the mapping is live and `len` long.
            unsafe { core::ptr::write_bytes(self.0, b, self.1) };
        }
        fn all(&self, b: u8) -> bool {
            // SAFETY: the mapping is live and `len` long.
            unsafe { core::slice::from_raw_parts(self.0, self.1) }
                .iter()
                .all(|&x| x == b)
        }
    }
    impl Drop for Map {
        fn drop(&mut self) {
            // SAFETY: unmaps our own mapping.
            unsafe { libc::munmap(self.0.cast(), self.1) };
        }
    }

    #[test]
    fn page_ranges() {
        assert_eq!(whole_pages(0x4000, 0x8000, 0x4000), (0x4000, 0xc000));
        assert_eq!(whole_pages(0x5000, 0x4000, 0x4000), (0x8000, 0x8000));
        assert_eq!(whole_pages(0x5000, 0x8000, 0x4000), (0x8000, 0xc000));
        assert_eq!(touched_pages(0x5000, 0x1000, 0x4000), (0x4000, 0x8000));
        assert_eq!(touched_pages(0x5000, 0x4000, 0x4000), (0x4000, 0xc000));
    }

    #[test]
    fn dispositions() {
        assert!(page_intact(PAGE_PRESENT | PAGE_REUSABLE));
        assert!(page_intact(PAGE_PRESENT | PAGE_DIRTY));
        assert!(!page_intact(PAGE_PRESENT));
        assert!(!page_intact(PAGE_REUSABLE));
        assert!(!page_intact(0));
    }

    #[test]
    fn write_after_reset_is_intact() {
        let hs = host_size();
        let m = Map::new(16 * hs);
        m.fill(0x55);
        // SAFETY: our own mapping.
        unsafe { reset(m.0 as usize, m.1, true, hs) };
        m.fill(0x66);
        // SAFETY: our own mapping.
        let st = unsafe { reset_undo(m.0 as usize, m.1, true, hs) };
        if host::REUSABLE {
            assert_eq!(st, 0);
        } else {
            assert_eq!(st, STATUS_CONFLICTING_ADDRESSES);
        }
        assert!(m.all(0x66));
    }

    #[test]
    fn untouched_after_reset_keeps_or_reports_lost() {
        let hs = host_size();
        let m = Map::new(8 * hs);
        m.fill(0x77);
        // SAFETY: our own mapping.
        unsafe { reset(m.0 as usize, m.1, true, hs) };
        // SAFETY: our own mapping.
        let st = unsafe { reset_undo(m.0 as usize, m.1, true, hs) };
        // without pressure the kernel keeps reusable pages: intact means every byte survived
        if st == 0 {
            assert!(m.all(0x77));
        } else {
            assert_eq!(st, STATUS_CONFLICTING_ADDRESSES);
        }
    }

    #[test]
    fn partial_pages_are_not_reset() {
        let hs = host_size();
        let m = Map::new(4 * hs);
        m.fill(0x11);
        // a range covering no host page whole leaves every byte alone
        // SAFETY: our own mapping.
        unsafe { reset(m.0 as usize + hs / 2, hs, true, hs) };
        assert!(m.all(0x11));
    }

    #[test]
    fn shared_views_need_no_undo() {
        // SAFETY: a shared view returns before touching memory.
        assert_eq!(unsafe { reset_undo(0x1000, 0x1000, false, 0x4000) }, 0);
    }
}
