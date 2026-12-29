// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The memory status Windows programs read (`GlobalMemoryStatusEx`, SystemPerformanceInformation:
//! engine patch arm64ec/0073). system.c's get_performance_info keeps Wine's code and takes
//! these four numbers on macOS when [`vmm_nt_memstatus`] answers.
//!
//! - Available physical memory = free + inactive + purgeable pages, at most the RAM size.
//!   `free_count` already includes the speculative pages (read-ahead dropped first), and purgeable
//!   volatile pages are dropped rather than compressed: Windows counts both as standby, so Wine's
//!   free + inactive made MemoryLoad read high (the .NET GC turns aggressive at 90 %, engines pick
//!   lower texture tiers). Purgeable pages can also sit on the inactive queue, hence the cap.
//! - Under the kernel's memory pressure (`kern.memorystatus_vm_pressure_level` warn or critical,
//!   the level the DXGI budget halves or quarters the local budget at) only free pages
//!   count: the kernel is already reclaiming the inactive and purgeable ones, and a program that
//!   sized itself on them would fight the DXGI budget that just shrank.
//! - macOS swap is dynamic (`vm.swapusage`'s total is 0 until a swap file exists, then grows by
//!   file), so it is reported as a system-managed pagefile of at least the RAM size with the unused
//!   part free: commit limit >= 2 x RAM, as on a Windows machine with a default pagefile (Titan
//!   Quest's TotalPageFile > TotalPhys rule holds).
//!
//! One `host_statistics64` snapshot per call; no allocation.

/// The answer, in bytes (engine/nt/vmmate_nt.h `struct vmm_memstatus`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemStatus {
    pub total_phys: u64,
    pub avail_phys: u64,
    pub total_swap: u64,
    pub avail_swap: u64,
}

/// One host snapshot, in pages and bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Snapshot {
    pub ram: u64,
    pub page: u64,
    pub free: u64,
    pub inactive: u64,
    pub purgeable: u64,
    /// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical (0: unknown).
    pub pressure: u32,
    pub swap_total: u64,
    pub swap_avail: u64,
}

/// `kern.memorystatus_vm_pressure_level`'s warn value (critical is 4).
pub const PRESSURE_WARN: u32 = 2;

/// The four numbers from one snapshot.
pub fn compute(s: &Snapshot) -> MemStatus {
    let avail = if s.pressure >= PRESSURE_WARN {
        s.free
    } else {
        s.free
            .saturating_add(s.inactive)
            .saturating_add(s.purgeable)
    };
    let avail_phys = avail.saturating_mul(s.page).min(s.ram);
    let (total_swap, avail_swap) = if s.swap_total < s.ram {
        (s.ram, s.swap_avail.saturating_add(s.ram - s.swap_total))
    } else {
        (s.swap_total, s.swap_avail)
    };
    MemStatus {
        total_phys: s.ram,
        avail_phys,
        total_swap,
        avail_swap: avail_swap.min(total_swap),
    }
}

#[cfg(target_os = "macos")]
mod darwin {
    use super::Snapshot;

    /// `vm_statistics64` (mach/vm_statistics.h), declared here as crate::mach does for the clock
    /// calls: the libc crate deprecates its Mach items.
    #[repr(C)]
    #[derive(Default)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    const HOST_VM_INFO64: i32 = 4;

    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics64(host: u32, flavor: i32, out: *mut i32, count: *mut u32) -> i32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        static mach_task_self_: u32;
    }

    fn sysctl<T: Default>(name: &[u8]) -> Option<T> {
        let mut v = T::default();
        let mut len = core::mem::size_of::<T>();
        // SAFETY: NUL-terminated name, a buffer of `len` bytes.
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr().cast(),
                (&mut v as *mut T).cast(),
                &mut len,
                core::ptr::null_mut(),
                0,
            )
        };
        (r == 0 && len == core::mem::size_of::<T>()).then_some(v)
    }

    #[repr(C)]
    #[derive(Default)]
    struct XswUsage {
        total: u64,
        avail: u64,
        used: u64,
        pagesize: u32,
        encrypted: i32,
    }

    pub fn snapshot() -> Option<Snapshot> {
        let ram: u64 = sysctl(b"hw.memsize\0")?;
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let mut vm = VmStatistics64::default();
        let mut count = (core::mem::size_of::<VmStatistics64>() / 4) as u32;
        // SAFETY: `vm` holds `count` integers; the host port is released below.
        let kr = unsafe {
            let host = mach_host_self();
            let kr = host_statistics64(
                host,
                HOST_VM_INFO64,
                (&mut vm as *mut VmStatistics64).cast(),
                &mut count,
            );
            mach_port_deallocate(mach_task_self_, host);
            kr
        };
        if kr != 0 || ram == 0 || page == 0 {
            return None;
        }
        let swap: XswUsage = sysctl(b"vm.swapusage\0").unwrap_or_default();
        Some(Snapshot {
            ram,
            page,
            free: vm.free_count as u64,
            inactive: vm.inactive_count as u64,
            purgeable: vm.purgeable_count as u64,
            pressure: sysctl::<i32>(b"kern.memorystatus_vm_pressure_level\0").unwrap_or(0) as u32,
            swap_total: swap.total,
            swap_avail: swap.avail,
        })
    }
}

/// The host snapshot (`None` on the Linux test host: Wine's /proc/meminfo answer stays).
pub fn snapshot() -> Option<Snapshot> {
    #[cfg(target_os = "macos")]
    return darwin::snapshot();
    #[cfg(not(target_os = "macos"))]
    None
}

/// get_performance_info on macOS: fills `*out` and returns 1, or 0 (Wine's numbers stay).
///
/// # Safety
/// `out` is valid for one write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_memstatus(out: *mut MemStatus) -> i32 {
    let Some(s) = snapshot() else { return 0 };
    // SAFETY: the caller's contract.
    unsafe { out.write(compute(&s)) };
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const PAGE: u64 = 16384;

    fn snap() -> Snapshot {
        Snapshot {
            ram: 8 * GIB,
            page: PAGE,
            free: GIB / PAGE,
            inactive: 2 * GIB / PAGE,
            purgeable: GIB / PAGE,
            pressure: 1,
            swap_total: 0,
            swap_avail: 0,
        }
    }

    #[test]
    fn standby_counts_purgeable() {
        let m = compute(&snap());
        assert_eq!(m.total_phys, 8 * GIB);
        assert_eq!(m.avail_phys, 4 * GIB);
    }

    #[test]
    fn available_capped_at_ram() {
        let mut s = snap();
        s.inactive = 7 * GIB / PAGE;
        s.purgeable = 3 * GIB / PAGE;
        assert_eq!(compute(&s).avail_phys, 8 * GIB);
    }

    #[test]
    fn pressure_counts_only_free() {
        let mut s = snap();
        s.pressure = PRESSURE_WARN;
        assert_eq!(compute(&s).avail_phys, GIB);
        s.pressure = 4;
        assert_eq!(compute(&s).avail_phys, GIB);
    }

    #[test]
    fn no_swap_file_is_a_ram_sized_pagefile() {
        let m = compute(&snap());
        assert_eq!(m.total_swap, 8 * GIB);
        assert_eq!(m.avail_swap, 8 * GIB);
    }

    #[test]
    fn small_swap_grows_to_ram_with_its_used_part() {
        let mut s = snap();
        s.swap_total = 2 * GIB;
        s.swap_avail = GIB;
        let m = compute(&s);
        assert_eq!(m.total_swap, 8 * GIB);
        assert_eq!(m.avail_swap, 7 * GIB);
    }

    #[test]
    fn big_swap_is_reported_as_is() {
        let mut s = snap();
        s.swap_total = 10 * GIB;
        s.swap_avail = 3 * GIB;
        let m = compute(&s);
        assert_eq!((m.total_swap, m.avail_swap), (10 * GIB, 3 * GIB));
    }

    #[test]
    fn host_snapshot_is_sane() {
        let Some(s) = snapshot() else { return };
        let m = compute(&s);
        assert!(m.total_phys > 0 && m.avail_phys <= m.total_phys);
        assert!(m.total_swap >= m.total_phys && m.avail_swap <= m.total_swap);
    }
}
