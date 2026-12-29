//! The C heap of `ucrtbase.dll` for translated Wine code (see
//! docs/designs/c2rust-pilot.md). Wine's PE modules allocate with ucrtbase's malloc; a module and
//! its `<m>_wine.dll` fallback share pointers (an export served by Rust, the matching free under a
//! kill switch served by Wine), so the translation must use the same heap. The i686 Rust target
//! links msvcrt.dll, whose heap is another one, hence these: ucrtbase's functions, resolved once.
#![cfg(windows)]

use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
}

fn proc(slot: &AtomicUsize, name: &[u8]) -> usize {
    proc_in(slot, crate::wide!("ucrtbase.dll"), name)
}

fn proc_in(slot: &AtomicUsize, dll: &[u16], name: &[u8]) -> usize {
    let p = slot.load(Ordering::Acquire);
    if p != 0 {
        return p;
    }
    // The first call resolves: the caller's last error stays its own. (A translated DllMain that
    // allocates gets here under the loader lock; LoadLibraryW of an already-loaded ucrtbase/msvcrt
    // only takes a reference there.)
    crate::sys::keep_last_error(|| {
        // SAFETY: a NUL-terminated wide name; the module stays loaded for the process.
        let m = unsafe { LoadLibraryW(dll.as_ptr()) };
        if m.is_null() {
            return 0;
        }
        // SAFETY: a loaded module and a NUL-terminated name.
        let p = unsafe { GetProcAddress(m, name.as_ptr()) } as usize;
        slot.store(p, Ordering::Release);
        p
    })
}

macro_rules! crt_fn {
    ($(#[$d:meta])* $f:ident ($($a:ident : $t:ty),*) -> $r:ty, $fail:expr) => {
        $(#[$d])*
        ///
        /// # Safety
        /// The C function's contract.
        #[allow(clippy::unused_unit, reason = "one macro arm for every C return type, `free`'s included")]
        pub unsafe fn $f($($a: $t),*) -> $r {
            static SLOT: AtomicUsize = AtomicUsize::new(0);
            let p = proc(&SLOT, concat!(stringify!($f), "\0").as_bytes());
            if p == 0 {
                return $fail;
            }
            // SAFETY: ucrtbase's export of this name has this C signature.
            unsafe { core::mem::transmute::<usize, unsafe extern "C" fn($($t),*) -> $r>(p)($($a),*) }
        }
    };
}

crt_fn!(
    /// ucrtbase's `malloc` (null if ucrtbase cannot be loaded).
    malloc(n: usize) -> *mut c_void, core::ptr::null_mut());
crt_fn!(
    /// ucrtbase's `calloc`.
    calloc(n: usize, size: usize) -> *mut c_void, core::ptr::null_mut());
crt_fn!(
    /// ucrtbase's `realloc`.
    realloc(p: *mut c_void, n: usize) -> *mut c_void, core::ptr::null_mut());
crt_fn!(
    /// ucrtbase's `free` (a leak if ucrtbase cannot be loaded).
    free(p: *mut c_void) -> (), ());

/// msvcrt.dll's export `name` (NUL-terminated), resolved once into `slot`; 0 if missing. For the
/// C library's variadic functions a translation calls (sprintf, ...): stable Rust cannot define
/// variadics, the UCRT has them only as header inlines, and the ARM64EC import libraries have no
/// EC symbols for msvcrt's variadics, so they are called through a pointer.
pub fn msvcrt(slot: &AtomicUsize, name: &[u8]) -> usize {
    proc_in(slot, crate::wide!("msvcrt.dll"), name)
}

/// The calling thread's TEB, as Wine's `NtCurrentTeb` header inline reads it (a translation calls
/// this instead: scripts/c2rust/translate.py rule R0). On arm64 and ARM64EC, vmmate's Wine keeps
/// the TEB in pthread TSD slot 6 (XNU zeroes x18 on every return to user mode; winnt.h
/// `WINE_ARM64_TEB_TSD`); on i386 it is at `fs:[0x18]`.
#[inline]
pub fn teb() -> *mut c_void {
    let teb: *mut c_void;
    #[cfg(target_arch = "aarch64")]
    // SAFETY: reads the thread pointer register and the TSD slot Wine's loader sets for every
    // thread it creates (the same three instructions as winnt.h's NtCurrentTeb).
    unsafe {
        core::arch::asm!("mrs {0}, tpidrro_el0", "and {0}, {0}, #~7", "ldr {0}, [{0}, #0x30]", out(reg) teb,
                         options(nostack, readonly, preserves_flags));
    }
    #[cfg(target_arch = "arm64ec")]
    // SAFETY: as on aarch64 (ARM64EC code runs on the same thread state).
    unsafe {
        core::arch::asm!("mrs {0}, tpidrro_el0", "and {0}, {0}, #~7", "ldr {0}, [{0}, #0x30]", out(reg) teb,
                         options(nostack, readonly, preserves_flags));
    }
    #[cfg(target_arch = "x86")]
    // SAFETY: the TEB's self pointer, NT_TIB.Self at fs:[0x18].
    unsafe {
        core::arch::asm!("mov {0}, dword ptr fs:[0x18]", out(reg) teb, options(nostack, readonly, preserves_flags));
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec", target_arch = "x86")))]
    {
        teb = core::ptr::null_mut();
    }
    teb
}
