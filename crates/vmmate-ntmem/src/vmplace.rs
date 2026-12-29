// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Placement of new views outside Wine's reserved areas: the free-area search of `map_view`
//! (docs/designs/rust-vm.md, increment b), from the address-space map instead of Wine's view
//! tree, without probe loops.
//!
//! Wine walked the gaps between its views and, inside each gap, tried `mach_vm_map(FIXED)` one
//! allocation granule (64 KiB) at a time: memory the host mapped outside Wine's views (dyld, the
//! dylibs and the shared cache, malloc zones, the emulator's code cache) made it fail thousands of
//! times per allocation on arm64 macOS (patches-arm64/0004 added a skip for that). Here the search
//! skips views (the address-space map) and host memory (a cache of host regions, filled from
//! `mach_vm_region` on a miss and kept between searches), and maps only where both are free:
//! normally no failed mapping at all, and one kernel query per host region per process.
//! Placement is unchanged: the first free fit bottom up (the last one top down), aligned.
//!
//! Runs under Wine's virtual mutex. macOS only (Mach VM calls); other hosts keep Wine's code.

use crate::stat::Counter;
use crate::vmspace::{Space, View};

/// Counters (`vmm_vm_stats`).
#[derive(Default, Debug)]
pub struct PlaceStats {
    /// Free-area searches.
    pub searches: Counter,
    /// Kernel queries for host regions (cache misses).
    pub lookups: Counter,
    /// Fixed mappings that failed although the range looked free (a host allocation raced us).
    pub collisions: Counter,
    /// Searches retried with an emptied host cache.
    pub retries: Counter,
}

impl PlaceStats {
    pub const fn new() -> PlaceStats {
        PlaceStats {
            searches: Counter::new(),
            lookups: Counter::new(),
            collisions: Counter::new(),
            retries: Counter::new(),
        }
    }
}

/// Host memory outside Wine's views that placement ran into, kept between searches so that each
/// region costs one kernel query per process instead of one per search. An entry only ever makes
/// the search skip an address range: a stale one (the host freed that memory) wastes address space,
/// never correctness; entries overlapping a view Wine releases are dropped ([`HostCache::forget`],
/// so Wine's own freed ranges are reused); and a search that finds nothing is retried once with an
/// empty cache.
pub struct HostCache {
    pub map: Space,
}

impl Default for HostCache {
    fn default() -> Self {
        Self::new()
    }
}

impl HostCache {
    pub const fn new() -> HostCache {
        HostCache { map: Space::new() }
    }

    /// Drop every entry overlapping `[base, base+size)`.
    pub fn forget(&mut self, base: usize, size: usize) {
        if self.map.is_empty() {
            return;
        }
        while let Some(v) = self.map.first_overlap(base, size) {
            if self.map.remove(v.base).is_err() {
                break;
            }
        }
    }

    /// Record host memory at `[s, e)` (replacing what overlaps it).
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "only the Mach region walk fills the cache")
    )]
    fn note(&mut self, s: usize, e: usize) {
        if e <= s {
            return;
        }
        self.forget(s, e - s);
        let _ = self.map.insert(View {
            base: s,
            size: e - s,
            prot: 0,
            cookie: 0,
        });
    }

    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "only the Mach region walk fills the cache")
    )]
    fn clear(&mut self) {
        while let Some(v) = self.map.next_after(0).or_else(|| self.map.find(0)) {
            if self.map.remove(v.base).is_err() {
                break;
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod mach {
    #[repr(C, packed(4))]
    #[derive(Default)]
    pub struct BasicInfo64 {
        pub protection: i32,
        pub max_protection: i32,
        pub inheritance: u32,
        pub shared: u32,
        pub reserved: u32,
        pub offset: u64,
        pub behavior: i32,
        pub user_wired_count: u16,
    }
    unsafe extern "C" {
        pub fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut BasicInfo64,
            count: *mut u32,
            object_name: *mut u32,
        ) -> i32;
        pub fn mach_vm_map(
            task: u32,
            address: *mut u64,
            size: u64,
            mask: u64,
            flags: i32,
            object: u32,
            offset: u64,
            copy: i32,
            cur: i32,
            max: i32,
            inherit: u32,
        ) -> i32;
        pub fn mach_vm_deallocate(task: u32, address: u64, size: u64) -> i32;
        pub fn mach_port_deallocate(task: u32, name: u32) -> i32;
        pub static mach_task_self_: u32;
    }
    pub const VM_REGION_BASIC_INFO_64: i32 = 9;
    pub const VM_FLAGS_FIXED: i32 = 0;
    pub const VM_PROT_ALL: i32 = 7;
    pub const VM_INHERIT_COPY: u32 = 1;
    pub const KERN_NO_SPACE: i32 = 3;
}

/// Outcome of one fixed mapping attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum Try {
    Mapped,
    /// Something is mapped there already.
    Occupied,
    /// Any other failure (out of memory): the search stops, as Wine's did.
    Failed,
}

/// Map `[addr, addr+size)` with `prot` unless anything is mapped there (Wine's
/// `anon_mmap_tryfixed`: `mach_vm_map(FIXED)` reserves it without replacing, then an anonymous
/// `mmap(MAP_FIXED)` makes it ordinary private memory).
#[cfg(target_os = "macos")]
pub fn try_fixed(addr: usize, size: usize, prot: i32) -> Try {
    let mut a = addr as u64;
    // SAFETY: Mach VM calls on our own task with local out-parameters; the mmap replaces only the
    // range we just reserved.
    unsafe {
        let task = mach::mach_task_self_;
        let kr = mach::mach_vm_map(
            task,
            &mut a,
            size as u64,
            0,
            mach::VM_FLAGS_FIXED,
            0,
            0,
            0,
            prot,
            mach::VM_PROT_ALL,
            mach::VM_INHERIT_COPY,
        );
        if kr == mach::KERN_NO_SPACE {
            return Try::Occupied;
        }
        if kr != 0 {
            return Try::Failed;
        }
        let p = libc::mmap(
            addr as *mut libc::c_void,
            size,
            prot,
            libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        if p as usize != addr {
            mach::mach_vm_deallocate(task, addr as u64, size as u64);
            return Try::Failed;
        }
    }
    Try::Mapped
}

/// The first host region at or above `addr`: (start, end), None when there is none.
#[cfg(target_os = "macos")]
pub fn region_from(addr: usize) -> Option<(usize, usize)> {
    region_info(addr).map(|(s, e, _)| (s, e))
}

/// The first host region at or above `addr`: (start, end, current protection).
#[cfg(target_os = "macos")]
pub fn region_info(addr: usize) -> Option<(usize, usize, i32)> {
    let mut a = addr as u64;
    let mut size = 0u64;
    let mut info = mach::BasicInfo64::default();
    let mut count = (core::mem::size_of::<mach::BasicInfo64>() / 4) as u32;
    let mut obj = 0u32;
    // SAFETY: querying our own task; out-parameters are local.
    let kr = unsafe {
        mach::mach_vm_region(
            mach::mach_task_self_,
            &mut a,
            &mut size,
            mach::VM_REGION_BASIC_INFO_64,
            &mut info,
            &mut count,
            &mut obj,
        )
    };
    if obj != 0 {
        // SAFETY: releasing the name right we were handed.
        unsafe { mach::mach_port_deallocate(mach::mach_task_self_, obj) };
    }
    let prot = info.protection;
    (kr == 0).then_some((a as usize, (a + size) as usize, prot))
}

#[inline]
fn align_up(x: usize, mask: usize) -> Option<usize> {
    x.checked_add(mask).map(|v| v & !mask)
}

#[inline]
fn align_down(x: usize, mask: usize) -> usize {
    x & !mask
}

/// The lowest known or actual host memory overlapping `[lo, hi)`: (start, end). Ranges that are
/// Wine views are not host memory (the caller checks views first); regions the kernel reports
/// that start inside a view are skipped past it by the caller's next round.
#[cfg(target_os = "macos")]
fn host_lowest(
    cache: &mut HostCache,
    stats: &PlaceStats,
    lo: usize,
    hi: usize,
) -> Option<(usize, usize)> {
    if let Some(v) = cache.map.first_overlap(lo, hi - lo) {
        return Some((v.base, v.end()));
    }
    stats.lookups.bump();
    match region_from(lo) {
        Some((s, e)) if s < hi => {
            cache.note(s, e);
            Some((s, e))
        }
        _ => None,
    }
}

/// The start of the highest known or actual host memory overlapping `[lo, hi)`.
#[cfg(target_os = "macos")]
fn host_highest_start(
    cache: &mut HostCache,
    stats: &PlaceStats,
    lo: usize,
    hi: usize,
) -> Option<usize> {
    let mut at = lo;
    let mut found = None;
    while at < hi {
        match host_lowest(cache, stats, at, hi) {
            Some((s, e)) => {
                found = Some(s);
                at = e.max(at + 1);
            }
            None => break,
        }
    }
    found
}

/// After a fixed mapping found `[start, hi)` occupied although nothing was known there.
#[cfg(target_os = "macos")]
fn learn_collision(cache: &mut HostCache, stats: &PlaceStats, start: usize, hi: usize) {
    stats.collisions.bump();
    stats.lookups.bump();
    match region_from(start) {
        Some((s, e)) if s < hi => cache.note(s, e),
        _ => cache.note(start, hi),
    }
}

/// One pass of [`map_free_area`] with the cache as it is.
#[cfg(target_os = "macos")]
#[allow(
    clippy::too_many_arguments,
    reason = "map_free_area's arguments, passed through unchanged"
)]
fn search(
    space: &Space,
    cache: &mut HostCache,
    stats: &PlaceStats,
    base: usize,
    end: usize,
    size: usize,
    top_down: bool,
    prot: i32,
    align_mask: usize,
) -> usize {
    if !top_down {
        let Some(mut start) = align_up(base, align_mask) else {
            return 0;
        };
        loop {
            if start >= end || end - start < size {
                return 0;
            }
            let hi = start + size;
            // a view, then host memory, in the way: continue after it
            let skip = match space.first_overlap(start, size) {
                Some(v) => Some(v.end()),
                None => host_lowest(cache, stats, start, hi).map(|(_, e)| e),
            };
            if let Some(e) = skip {
                match align_up(e, align_mask) {
                    Some(s) if s > start => start = s,
                    _ => return 0,
                }
                continue;
            }
            match try_fixed(start, size, prot) {
                Try::Mapped => return start,
                Try::Failed => return 0,
                Try::Occupied => learn_collision(cache, stats, start, hi),
            }
        }
    } else {
        let Some(top) = end.checked_sub(size) else {
            return 0;
        };
        let mut start = align_down(top, align_mask);
        loop {
            if start < base || start > top {
                return 0;
            }
            let hi = start + size;
            // a view, then host memory, in the way: go below the lowest view / highest region
            let below = match space.first_overlap(start, size) {
                Some(v) => Some(v.base),
                None => host_highest_start(cache, stats, start, hi),
            };
            if let Some(b) = below {
                match b.checked_sub(size) {
                    Some(n) if align_down(n, align_mask) < start => {
                        start = align_down(n, align_mask)
                    }
                    _ => return 0,
                }
                continue;
            }
            match try_fixed(start, size, prot) {
                Try::Mapped => return start,
                Try::Failed => return 0,
                Try::Occupied => learn_collision(cache, stats, start, hi),
            }
        }
    }
}

/// Find and map `size` bytes (host-page multiple) at an address aligned to `align_mask + 1`
/// inside `[base, end)`, where neither a view nor host memory is; bottom up, or top down. Returns
/// the address, or 0 if nothing fits (or a mapping failed for another reason than an occupied
/// range). A failed search is retried once with an empty host cache, so a stale entry never makes
/// an allocation fail.
#[cfg(target_os = "macos")]
#[allow(
    clippy::too_many_arguments,
    reason = "Wine's map_free_area arguments, plus the maps and counters"
)]
pub fn map_free_area(
    space: &Space,
    cache: &mut HostCache,
    stats: &PlaceStats,
    base: usize,
    end: usize,
    size: usize,
    top_down: bool,
    prot: i32,
    align_mask: usize,
) -> usize {
    stats.searches.bump();
    if size == 0 || end <= base || end - base < size {
        return 0;
    }
    let r = search(
        space, cache, stats, base, end, size, top_down, prot, align_mask,
    );
    if r != 0 || cache.map.is_empty() {
        return r;
    }
    stats.retries.bump();
    cache.clear();
    search(
        space, cache, stats, base, end, size, top_down, prot, align_mask,
    )
}

/// A placement request inside Wine's reserved areas (`map_reserved_area`): the areas (address
/// order), the limits, the preloader's own reservation to skip.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ReservedReq {
    /// `count` (base, size) pairs in address order.
    pub areas: *const u64,
    pub count: usize,
    pub limit_low: usize,
    pub limit_high: usize,
    pub size: usize,
    pub top_down: i32,
    pub align_mask: usize,
    pub host_mask: usize,
    pub preload_start: usize,
    pub preload_end: usize,
}

/// Wine's allocation granularity: inside the reserved areas a 64 KiB granule holding any part of a
/// view is not free (Wine's free ranges are kept in granules, as Windows reserves them), even when
/// the view starts or ends inside it (a partial free, a placeholder split).
const GRANULE_MASK: usize = 0xffff;

/// The length from `start` (granule aligned) to the end of the granule holding `start + size - 1`.
fn granules(start: usize, size: usize) -> usize {
    ((start + size + GRANULE_MASK) & !GRANULE_MASK) - start
}

/// The aligned place for `size` bytes in `[lo, hi)` whose 64 KiB granules hold no view: the lowest
/// (bottom up) or the highest (top down); Wine's `find_reserved_free_area` over its free ranges.
fn gap_in(
    space: &Space,
    lo: usize,
    hi: usize,
    size: usize,
    top_down: bool,
    mask: usize,
) -> Option<usize> {
    let lo = align_up(lo, mask)?;
    if hi < lo || hi - lo < size {
        return None;
    }
    if !top_down {
        let mut start = lo;
        loop {
            if start > hi || hi - start < size {
                return None;
            }
            match space.first_overlap(start, granules(start, size)) {
                Some(v) => start = align_up(v.end(), mask)?,
                None => return Some(start),
            }
        }
    } else {
        let mut start = align_down(hi - size, mask);
        loop {
            if start < lo {
                return None;
            }
            match space.first_overlap(start, granules(start, size)) {
                Some(v) => {
                    let n = align_down((v.base & !GRANULE_MASK).checked_sub(size)?, mask);
                    if n >= start {
                        return None;
                    }
                    start = n;
                }
                None => return Some(start),
            }
        }
    }
}

/// Wine's `find_reserved_free_area_outside_preloader` for one clipped area.
fn area_outside_preloader(
    space: &Space,
    r: &ReservedReq,
    start: usize,
    end: usize,
) -> Option<usize> {
    let td = r.top_down != 0;
    let (ps, pe) = (r.preload_start, r.preload_end);
    let (mut start, mut end) = (start, end);
    if ps < pe {
        if pe >= end {
            if ps <= start {
                return None;
            }
            if ps < end {
                end = ps;
            }
        } else if ps <= start {
            if pe > start {
                start = pe;
            }
        } else if td {
            if let Some(a) = gap_in(space, pe, end, r.size, td, r.align_mask) {
                return Some(a);
            }
            end = ps;
        } else {
            if let Some(a) = gap_in(space, start, ps, r.size, td, r.align_mask) {
                return Some(a);
            }
            start = pe;
        }
    }
    gap_in(space, start, end, r.size, td, r.align_mask)
}

/// Wine's reserved areas (`reserved_areas`, the list `mmap_add_reserved_area` and
/// `mmap_remove_reserved_area` keep), copied here after each change to it (patch arm64ec/0094) so
/// that placement and `mmap_is_in_reserved_area` read them without walking Wine's list. The copy
/// is exact: the same (base, size) pairs in the same order, so every answer from it is Wine's.
/// Fixed capacity (no allocator); a list longer than [`AREAS_MAX`] is refused and the caller
/// goes back to Wine's list.
pub struct Areas {
    n: usize,
    /// A push since the last clear did not fit: the copy is not all of Wine's list.
    overflow: bool,
    a: [[u64; 2]; AREAS_MAX],
}

/// Reserved areas the copy holds (the preloader's few, the low-memory holes of `mmap_init`).
pub const AREAS_MAX: usize = 1024;

impl Default for Areas {
    fn default() -> Self {
        Self::new()
    }
}

impl Areas {
    pub const fn new() -> Areas {
        Areas {
            n: 0,
            overflow: false,
            a: [[0; 2]; AREAS_MAX],
        }
    }

    pub fn clear(&mut self) {
        self.n = 0;
        self.overflow = false;
    }

    /// Append the next area of Wine's list; false when the copy is full (the copy is then
    /// incomplete until the next [`Areas::clear`]).
    pub fn push(&mut self, base: usize, size: usize) -> bool {
        if self.n == AREAS_MAX {
            self.overflow = true;
            return false;
        }
        self.a[self.n] = [base as u64, size as u64];
        self.n += 1;
        true
    }

    /// Every push since the last clear fit: the copy is all of Wine's list.
    pub fn complete(&self) -> bool {
        !self.overflow
    }

    /// The (base, size) pairs in Wine's order.
    pub fn pairs(&self) -> &[[u64; 2]] {
        &self.a[..self.n]
    }

    /// Wine's `mmap_is_in_reserved_area`, the same walk over the same list: 1 if `addr` is in
    /// an area that holds all of `[addr, addr + size)`, -1 if the area holding `addr` ends
    /// before `addr + size`, 0 if no area holds `addr` (pointer sums wrap as in C).
    pub fn contains(&self, addr: usize, size: usize) -> i32 {
        for &[b, s] in self.pairs() {
            let (base, end) = (b as usize, (b as usize).wrapping_add(s as usize));
            if base > addr {
                break;
            }
            if end <= addr {
                continue;
            }
            return if end < addr.wrapping_add(size) { -1 } else { 1 };
        }
        0
    }
}

/// Wine's `map_reserved_area` search (not the mapping): the address inside a reserved area, 0 if
/// none fits. Pure computation over the address-space map, so verify mode compares it with Wine's.
pub fn reserved_free_area(space: &Space, r: &ReservedReq) -> usize {
    let areas = if r.count == 0 {
        &[][..]
    } else {
        // SAFETY: the caller passes `count` (base, size) pairs.
        unsafe { core::slice::from_raw_parts(r.areas.cast::<[u64; 2]>(), r.count) }
    };
    reserved_free_area_in(space, areas, r)
}

/// [`reserved_free_area`] over the given areas instead of `r.areas` (the copy in [`Areas`]).
pub fn reserved_free_area_in(space: &Space, areas: &[[u64; 2]], r: &ReservedReq) -> usize {
    let n = areas.len();
    let area = |i: usize| -> (usize, usize) {
        let [b, s] = areas[i];
        (b as usize, (b as usize).saturating_add(s as usize))
    };
    let clip = |s: usize, e: usize| -> (usize, usize) {
        let s = if s < r.limit_low {
            (r.limit_low + r.host_mask) & !r.host_mask
        } else {
            s
        };
        let e = if e > r.limit_high {
            r.limit_high & !r.host_mask
        } else {
            e
        };
        (s, e)
    };
    if r.top_down != 0 {
        for i in (0..n).rev() {
            let (s, e) = area(i);
            if s >= r.limit_high {
                continue;
            }
            if e <= r.limit_low {
                return 0;
            }
            let (s, e) = clip(s, e);
            if let Some(a) = area_outside_preloader(space, r, s, e) {
                return a;
            }
        }
    } else {
        for i in 0..n {
            let (s, e) = area(i);
            if s >= r.limit_high {
                return 0;
            }
            if e <= r.limit_low {
                continue;
            }
            let (s, e) = clip(s, e);
            if let Some(a) = area_outside_preloader(space, r, s, e) {
                return a;
            }
        }
    }
    0
}

#[cfg(test)]
mod reserved_tests {
    use super::*;

    #[test]
    fn reserved_search() {
        let mut s = Space::new();
        let areas = [0x10000u64, 0x67ff_0000, 0x7f00_0000, 0xff_0000];
        let mut r = ReservedReq {
            areas: areas.as_ptr(),
            count: 2,
            limit_low: 0,
            limit_high: 0x8000_0000,
            size: 0x10000,
            top_down: 0,
            align_mask: 0xffff,
            host_mask: 0xfff,
            preload_start: 0,
            preload_end: 0,
        };
        assert_eq!(reserved_free_area(&s, &r), 0x10000);
        s.insert(View {
            base: 0x10000,
            size: 0x30000,
            prot: 0,
            cookie: 0,
        })
        .unwrap();
        assert_eq!(reserved_free_area(&s, &r), 0x40000);
        // top down: the top of the second area
        r.top_down = 1;
        assert_eq!(reserved_free_area(&s, &r), 0x7fff_0000 - 0x10000);
        // limit below the second area: the top of the first
        r.limit_high = 0x7000_0000;
        assert_eq!(reserved_free_area(&s, &r), 0x6800_0000 - 0x10000);
        // the preloader's range is skipped
        r.preload_start = 0x6000_0000;
        r.preload_end = 0x6800_0000;
        assert_eq!(reserved_free_area(&s, &r), 0x6000_0000 - 0x10000);
        // a view starting inside a granule makes the whole granule taken (bottom up)
        r.top_down = 0;
        r.preload_start = 0;
        r.preload_end = 0;
        r.limit_high = 0x8000_0000;
        s.insert(View {
            base: 0x44000,
            size: 0x4000,
            prot: 0,
            cookie: 0,
        })
        .unwrap();
        r.size = 0x1000;
        assert_eq!(reserved_free_area(&s, &r), 0x50000);
        // top down below a view that starts inside the top granule
        s.insert(View {
            base: 0x7ffe_4000,
            size: 0x1000,
            prot: 0,
            cookie: 0,
        })
        .unwrap();
        r.top_down = 1;
        assert_eq!(reserved_free_area(&s, &r), 0x7ffd_0000);
        r.top_down = 0;
        // nothing fits
        r.size = 0x8000_0000;
        assert_eq!(reserved_free_area(&s, &r), 0);
        // the copy of Wine's list answers the same as the request's own pairs
        let mut copy = Areas::new();
        copy.push(0x10000, 0x67ff_0000);
        copy.push(0x7f00_0000, 0xff_0000);
        for (size, td) in [(0x1000, 0), (0x1000, 1), (0x10000, 0), (0x8000_0000, 0)] {
            r.size = size;
            r.top_down = td;
            assert_eq!(
                reserved_free_area_in(&s, copy.pairs(), &r),
                reserved_free_area(&s, &r)
            );
        }
    }

    /// `Areas::contains` against a transcription of Wine's `mmap_is_in_reserved_area` loop.
    #[test]
    fn reserved_contains() {
        let list = [
            (0x10000usize, 0x10000usize),
            (0x40000, 0x20000),
            (0x7f00_0000, 0xff_0000),
            (usize::MAX - 0xffff, 0xffff),
        ];
        let mut a = Areas::new();
        for &(b, s) in &list {
            assert!(a.push(b, s));
        }
        let wine = |addr: usize, size: usize| -> i32 {
            for &(b, s) in &list {
                if b > addr {
                    break;
                }
                if b.wrapping_add(s) <= addr {
                    continue;
                }
                if b.wrapping_add(s) < addr.wrapping_add(size) {
                    return -1;
                }
                return 1;
            }
            0
        };
        let probes = [
            0usize,
            0xffff,
            0x10000,
            0x1ffff,
            0x20000,
            0x3ffff,
            0x40000,
            0x5f000,
            0x60000,
            0x7f00_0000,
            0x7fef_ffff,
            0x7ff0_0000,
            usize::MAX - 0x10,
            usize::MAX,
        ];
        for &p in &probes {
            for size in [0usize, 1, 0x1000, 0x10000, 0x20000, 0x100_0000] {
                assert_eq!(a.contains(p, size), wine(p, size), "{p:#x} {size:#x}");
            }
        }
        assert_eq!(a.contains(0x10000, 0x10000), 1);
        assert_eq!(a.contains(0x10000, 0x10001), -1);
        assert_eq!(a.contains(0x0, 0x20000), 0);
        a.clear();
        assert_eq!(a.contains(0x10000, 0x1000), 0);
        for i in 0..AREAS_MAX {
            assert!(a.push(i * 0x20000, 0x10000));
        }
        assert!(a.complete());
        assert!(!a.push(usize::MAX - 0x10000, 0x1000));
        assert!(!a.complete());
        assert_eq!(a.pairs().len(), AREAS_MAX);
        a.clear();
        assert!(a.complete());
        assert!(a.push(0x10000, 0x10000));
        assert!(a.complete());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    fn unmap(a: usize, s: usize) {
        // SAFETY: unmaps only ranges this test mapped (or reserved) itself.
        unsafe { libc::munmap(a as *mut libc::c_void, s) };
    }

    /// A private 64 MiB window of free address space for the test: far above where the kernel
    /// places mmap(NULL) (other tests run in parallel and map memory), checked free.
    fn window() -> usize {
        let w = 0x5a5a_0000_0000usize;
        if let Some((s, _)) = region_from(w) {
            assert!(s >= w + (64 << 20), "test window not free");
        }
        w
    }

    #[test]
    fn skips_views_and_host_regions() {
        let w = window();
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let mut s = Space::new();
        let mut c = HostCache::new();
        let st = PlaceStats::default();
        // a view at the bottom, host memory (no view) above it
        s.insert(View {
            base: w,
            size: 0x20000,
            prot: 0,
            cookie: 0,
        })
        .unwrap();
        assert_eq!(try_fixed(w + 0x30000, 0x10000, rw), Try::Mapped);
        let a = map_free_area(
            &s,
            &mut c,
            &st,
            w,
            w + (64 << 20),
            0x10000,
            false,
            rw,
            0xffff,
        );
        assert_eq!(a, w + 0x20000);
        // the next one: past the host memory, which the cache now knows
        s.insert(View {
            base: a,
            size: 0x10000,
            prot: 0,
            cookie: 0,
        })
        .unwrap();
        let b = map_free_area(
            &s,
            &mut c,
            &st,
            w,
            w + (64 << 20),
            0x10000,
            false,
            rw,
            0xffff,
        );
        assert_eq!(b, w + 0x40000);
        assert_eq!(st.collisions.get(), 0);
        let lookups = st.lookups.get();
        s.insert(View {
            base: b,
            size: 0x10000,
            prot: 0,
            cookie: 0,
        })
        .unwrap();
        let b2 = map_free_area(
            &s,
            &mut c,
            &st,
            w,
            w + (64 << 20),
            0x10000,
            false,
            rw,
            0xffff,
        );
        assert_eq!(b2, w + 0x50000);
        assert!(
            st.lookups.get() <= lookups + 1,
            "known host memory is not looked up again"
        );
        // top down below host memory at the top of the range
        let top = w + (64 << 20);
        assert_eq!(try_fixed(top - 0x10000, 0x10000, rw), Try::Mapped);
        let d = map_free_area(&s, &mut c, &st, w, top, 0x20000, true, rw, 0xffff);
        assert_eq!(d, top - 0x30000);
        // a stale cache entry (the host memory went away) cannot make a search fail
        unmap(w + 0x30000, 0x10000);
        let e = map_free_area(
            &s,
            &mut c,
            &st,
            w + 0x30000,
            w + 0x40000,
            0x10000,
            false,
            rw,
            0xffff,
        );
        assert_eq!(e, w + 0x30000);
        assert_eq!(st.retries.get(), 1);
        // nothing fits
        assert_eq!(
            map_free_area(&s, &mut c, &st, w, w + 0x20000, 0x10000, false, rw, 0xffff),
            0
        );
        for (p, l) in [
            (w + 0x20000, 0x10000),
            (e, 0x10000),
            (b, 0x10000),
            (b2, 0x10000),
            (d, 0x20000),
            (top - 0x10000, 0x10000),
        ] {
            unmap(p, l);
        }
    }

    #[test]
    fn forget_drops_overlaps() {
        let mut c = HostCache::new();
        c.note(0x10000, 0x30000);
        c.note(0x40000, 0x50000);
        c.forget(0x20000, 0x28000);
        assert!(c.map.find(0x10000).is_none());
        assert!(c.map.find(0x48000).is_none());
        c.note(0x60000, 0x70000);
        assert!(c.map.find(0x60000).is_some());
    }
}
