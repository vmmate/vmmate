//! Guest memory for the native system-DLL implementations (`nheap`, `ncrt`): in a WoW64
//! process the i386 guest's addresses are host addresses (the entitled engine maps the low
//! 4 GiB at its real addresses), so a guest pointer is used as is. The unit tests run on the
//! host, where the low 4 GiB is not mappable: they put guest address 0 at a host reservation
//! ([`test_base`]).

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(test)]
static BASE: AtomicUsize = AtomicUsize::new(0);

/// Lowest guest address the native implementations dereference: smaller pointers (NULL plus
/// a field offset) decline, so Wine's x86 code raises the access violation the app expects.
pub const MIN_PTR: u32 = 0x10000;

/// The host address of guest address `a`.
#[inline(always)]
pub fn gp(a: u32) -> *mut u8 {
    #[cfg(test)]
    return (BASE.load(Ordering::Relaxed) + a as usize) as *mut u8;
    // the WoW64 process: guest address = host address (no load on the call path)
    #[cfg(not(test))]
    return a as usize as *mut u8;
}

#[inline(always)]
pub fn rd32(a: u32) -> u32 {
    // SAFETY: callers pass guest memory the export may read (as its x86 code would).
    unsafe { std::ptr::read_unaligned(gp(a) as *const u32) }
}

#[inline(always)]
pub fn rd16(a: u32) -> u16 {
    // SAFETY: as rd32.
    unsafe { std::ptr::read_unaligned(gp(a) as *const u16) }
}

#[inline(always)]
pub fn rd8(a: u32) -> u8 {
    // SAFETY: as rd32.
    unsafe { *gp(a) }
}

#[inline(always)]
pub fn wr32(a: u32, v: u32) {
    // SAFETY: callers pass guest memory the export may write.
    unsafe { std::ptr::write_unaligned(gp(a) as *mut u32, v) }
}

pub fn zero(a: u32, n: u32) {
    // SAFETY: [a, a+n) is guest memory the caller owns.
    unsafe { std::ptr::write_bytes(gp(a), 0, n as usize) }
}

/// memmove semantics.
pub fn copy(dst: u32, src: u32, n: u32) {
    // SAFETY: both ranges are guest memory the caller may access.
    unsafe { std::ptr::copy(gp(src), gp(dst), n as usize) }
}

/// For the unit tests: 1.25 GiB of host memory standing in for guest addresses 0..0x5000_0000
/// (reserved once; later calls return the same base).
#[cfg(test)]
pub fn test_base() -> usize {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: an anonymous reservation for the test process's lifetime.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x5000_0000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);
        BASE.store(base as usize, Ordering::Relaxed);
    });
    BASE.load(Ordering::Relaxed)
}
