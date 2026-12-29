// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The Darwin host (the product): libSystem calls, as the server made them before the split.

/// This process's phys_footprint (bytes).
pub fn own_footprint() -> u64 {
    // SAFETY: libc::rusage_info_v4 is plain C data; all-zero is a valid value.
    let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: ri is a writable rusage_info_v4; the flavor matches it.
    let r = unsafe {
        libc::proc_pid_rusage(
            std::process::id() as i32,
            libc::RUSAGE_INFO_V4,
            (&mut ri as *mut libc::rusage_info_v4).cast(),
        )
    };
    if r == 0 { ri.ri_phys_footprint } else { 0 }
}

/// The allocator's view: (blocks, bytes in use, bytes allocated), over every malloc zone.
pub fn malloc_stats() -> (u32, usize, usize) {
    #[repr(C)]
    #[derive(Default)]
    struct MStats {
        blocks: u32,
        in_use: usize,
        max_in_use: usize,
        allocated: usize,
    }
    unsafe extern "C" {
        fn malloc_zone_statistics(zone: *mut core::ffi::c_void, stats: *mut MStats);
    }
    let mut st = MStats::default();
    // SAFETY: null zone = all zones; st is a valid malloc_statistics_t.
    unsafe { malloc_zone_statistics(core::ptr::null_mut(), &mut st) };
    (st.blocks, st.in_use, st.allocated)
}

// ---- sha256 (CommonCrypto, libSystem) ----

unsafe extern "C" {
    // CC_SHA256_CTX is 104 bytes; an aligned u32 array covers it.
    fn CC_SHA256_Init(ctx: *mut [u32; 26]) -> i32;
    fn CC_SHA256_Update(ctx: *mut [u32; 26], data: *const u8, len: u32) -> i32;
    fn CC_SHA256_Final(md: *mut u8, ctx: *mut [u32; 26]) -> i32;
}

pub struct Sha256([u32; 26]);

impl Sha256 {
    pub fn new() -> Sha256 {
        let mut c = [0u32; 26];
        // SAFETY: c is at least as large as CC_SHA256_CTX.
        unsafe { CC_SHA256_Init(&mut c) };
        Sha256(c)
    }
    pub fn update(&mut self, mut d: &[u8]) {
        while !d.is_empty() {
            let n = d.len().min(1 << 30);
            // SAFETY: d[..n] is readable; the context was initialised.
            unsafe { CC_SHA256_Update(&mut self.0, d.as_ptr(), n as u32) };
            d = &d[n..];
        }
    }
    pub fn finish(mut self) -> [u8; 32] {
        let mut md = [0u8; 32];
        // SAFETY: md has the 32 bytes CC_SHA256_Final writes.
        unsafe { CC_SHA256_Final(md.as_mut_ptr(), &mut self.0) };
        md
    }
}
