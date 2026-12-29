// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-msvcrt/LICENSE)
//! vmmate's msvcrt.dll: the exports of `vmmate_crt::crt_exports!` in Rust, the rest
//! Wine's (`msvcrt_wine.dll`). Built per face by `scripts/build-module.py msvcrt`. This DLL's own
//! CRT imports go to ucrtbase (the API sets), never to msvcrt.dll.
//! Switches: `VMMATE_MSVCRT_WINE=export,...`, `VMMATE_MSVCRT_VERIFY`, `VMMATE_MODSTATS`.

// LLVM's loop-idiom pass must not turn the CRT's own loops into calls to memset/memcpy/strlen/wcslen:
// in this DLL those names are our exports, so the call recurses.
// scripts/build-module.py builds the CRT modules with -disable-loop-idiom-all and refuses a DLL whose
// exported mem/str/wcs functions call themselves (check_crt_calls). Not #![no_builtins]: a
// no_builtins crate is left out of the fat LTO and its references into it fail to link.

#[cfg(windows)]
use core::ffi::c_void;
#[cfg(windows)]
use vmmate_crt::imp::{self, Cmp};

#[cfg(windows)]
vmmate_crt::crt_exports!(MSVCRT = "msvcrt";
    #[lean] fn strncmp(a: *const u8, b: *const u8, n: usize) -> i32 => imp::msvcrt_strncmp;
    #[lean] fn _vsnprintf(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> i32 => stdio::vsnprintf;
    #[lean] fn vsnprintf(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> i32 => stdio::vsnprintf;
    #[lean] fn _vsnprintf_l(s: *mut u8, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> i32 => stdio::vsnprintf_l;
    #[lean] fn vsprintf(s: *mut u8, f: *const u8, ap: *const c_void) -> i32 => stdio::vsprintf;
    #[lean] fn _vscprintf(f: *const u8, ap: *const c_void) -> i32 => stdio::vscprintf;
    #[lean] fn _vsnwprintf(s: *mut u16, n: usize, f: *const u16, ap: *const c_void) -> i32 => stdio::vsnwprintf;
    #[lean] fn _vsnwprintf_l(s: *mut u16, n: usize, f: *const u16, l: *mut c_void, ap: *const c_void) -> i32 => stdio::vsnwprintf_l;
    #[lean] fn _vswprintf(s: *mut u16, f: *const u16, ap: *const c_void) -> i32 => stdio::vswprintf;
    #[lean] fn vswprintf(s: *mut u16, f: *const u16, ap: *const c_void) -> i32 => stdio::vswprintf;
    #[lean] fn _vscwprintf(f: *const u16, ap: *const c_void) -> i32 => stdio::vscwprintf;
    fn _vsnprintf_s(s: *mut u8, z: usize, n: usize, f: *const u8, ap: *const c_void) -> i32 => stdio::vsnprintf_s;
    fn _vsnprintf_s_l(s: *mut u8, z: usize, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> i32 => stdio::vsnprintf_s_l;
    fn _vsnwprintf_s(s: *mut u16, z: usize, n: usize, f: *const u16, ap: *const c_void) -> i32 => stdio::vsnwprintf_s;
    fn _vsnwprintf_s_l(s: *mut u16, z: usize, n: usize, f: *const u16, l: *mut c_void, ap: *const c_void) -> i32 => stdio::vsnwprintf_s_l;
    fn vsprintf_s(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> i32 => stdio::vsprintf_s;
    fn _vscprintf_l(f: *const u8, l: *mut c_void, ap: *const c_void) -> i32 => stdio::vscprintf_l;
    fn _vscwprintf_l(f: *const u16, l: *mut c_void, ap: *const c_void) -> i32 => stdio::vscwprintf_l;
    fn _mkgmtime(t: *mut vmmate_crt::time::Tm) -> isize => mkgmtime;
);

/// `_mkgmtime`: `_mkgmtime32` on i386 (msvcrt.spec `-arch=win32 _mkgmtime(ptr) _mkgmtime32`),
/// `_mkgmtime64` elsewhere, so the result is pointer-sized (`isize`) on both, as is the
/// signature a decline uses for Wine's export.
///
/// # Safety
/// The export's contract.
#[cfg(windows)]
unsafe fn mkgmtime(t: *mut vmmate_crt::time::Tm) -> Option<isize> {
    #[cfg(target_arch = "x86")]
    // SAFETY: the caller's `tm`.
    let r = unsafe { crt2_face::u_mkgmtime32(t) }.map(|r| r as isize);
    #[cfg(not(target_arch = "x86"))]
    // SAFETY: the caller's `tm`.
    let r = unsafe { crt2_face::u_mkgmtime64(t) }.map(|r| r as isize);
    r
}

/// The printf family: vmmate_crt::fmt with this process's float state (the thread locale's
/// decimal point and `_get_output_format`, both Wine's msvcrt state in `msvcrt_wine.dll`).
#[cfg(windows)]
mod stdio {
    #![allow(clippy::missing_safety_doc, reason = "each is its export's C contract")]
    use super::MSVCRT;
    use core::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vmmate_crt::fmt::{self, FloatInfo};

    /// One export of Wine's copy, resolved on first use (0: not yet, 1: absent); only a lookup
    /// outside another one is cached (as `Module::wine_fn`).
    fn proc(cache: &AtomicUsize, name: &str) -> Option<usize> {
        match cache.load(Ordering::Acquire) {
            0 => {
                let a = MSVCRT.wine_proc(name);
                if !vmmate_modrt::resolving() {
                    cache.store(a.unwrap_or(1), Ordering::Release);
                }
                a
            }
            1 => None,
            a => Some(a),
        }
    }

    /// `localeconv()->decimal_point[0]` (ASCII only) and `_get_output_format()`.
    fn float_info() -> Option<FloatInfo> {
        static LC: AtomicUsize = AtomicUsize::new(0);
        static OF: AtomicUsize = AtomicUsize::new(0);
        let lc = proc(&LC, "localeconv")?;
        let of = proc(&OF, "_get_output_format")?;
        // SAFETY: msvcrt's `struct lconv *localeconv(void)` (decimal_point is the first field)
        // and `unsigned int _get_output_format(void)`.
        unsafe {
            let lc: unsafe extern "C" fn() -> *const *const u8 = core::mem::transmute(lc);
            let of: unsafe extern "C" fn() -> u32 = core::mem::transmute(of);
            let l = lc();
            if l.is_null() || (*l).is_null() {
                return None;
            }
            let dp = **l;
            if dp == 0 || dp >= 0x80 {
                return None;
            }
            // _TWO_DIGIT_EXPONENT
            Some(FloatInfo {
                decimal_point: dp,
                three_digit_exp: of() & 1 == 0,
            })
        }
    }

    /// The float state of an `_l` call: the thread's for NULL, the locale object's decimal point
    /// under `VMMATE_CRT2`, else none (floating point is then Wine's).
    fn float_info_l(l: *mut c_void) -> Option<FloatInfo> {
        static OF: AtomicUsize = AtomicUsize::new(0);
        if l.is_null() {
            return float_info();
        }
        if !vmmate_crt::crt2::on() {
            return None;
        }
        // SAFETY: the caller's locale object of this face's Wine copy.
        let dp = unsafe { vmmate_crt::crt2::object_decimal_point(l, false)? };
        let of = proc(&OF, "_get_output_format")?;
        // SAFETY: msvcrt's `unsigned int _get_output_format(void)`.
        let of = unsafe {
            let of: unsafe extern "C" fn() -> u32 = core::mem::transmute(of);
            of()
        };
        (dp < 0x80).then_some(FloatInfo {
            decimal_point: dp,
            three_digit_exp: of & 1 == 0,
        })
    }

    /// The `_s` and `_l` forms we serve (`VMMATE_CRT2`): Wine's `vsnprintf_s_l_opt`.
    fn report(e: i32) {
        vmmate_crt::imp::invalid_parameter(&MSVCRT, e);
    }
    pub unsafe fn vsnprintf_s(
        s: *mut u8,
        size: usize,
        count: usize,
        f: *const u8,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { vsnprintf_s_l(s, size, count, f, core::ptr::null_mut(), ap) }
    }
    pub unsafe fn vsnprintf_s_l(
        s: *mut u8,
        size: usize,
        count: usize,
        f: *const u8,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        if !vmmate_crt::crt2::on() {
            return None;
        }
        let fl: fmt::FloatSrc<'_> = &|| float_info_l(l);
        // SAFETY: the export's contract.
        unsafe { fmt::vsnprintf_s(s, size, count, f, ap, fmt::Dialect::Msvcrt, &report, fl) }
    }
    pub unsafe fn vsnwprintf_s(
        s: *mut u16,
        size: usize,
        count: usize,
        f: *const u16,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { vsnwprintf_s_l(s, size, count, f, core::ptr::null_mut(), ap) }
    }
    pub unsafe fn vsnwprintf_s_l(
        s: *mut u16,
        size: usize,
        count: usize,
        f: *const u16,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        if !vmmate_crt::crt2::on() {
            return None;
        }
        let fl: fmt::FloatSrc<'_> = &|| float_info_l(l);
        // SAFETY: the export's contract.
        unsafe { fmt::vsnprintf_s(s, size, count, f, ap, fmt::Dialect::Msvcrt, &report, fl) }
    }
    pub unsafe fn vsprintf_s(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> Option<i32> {
        if !vmmate_crt::crt2::on() {
            return None;
        }
        // SAFETY: the export's contract (Wine: vsnprintf).
        unsafe { vsnprintf(s, n, f, ap) }
    }
    pub unsafe fn vscprintf_l(f: *const u8, l: *mut c_void, ap: *const c_void) -> Option<i32> {
        if !vmmate_crt::crt2::on() {
            return None;
        }
        // SAFETY: the export's contract (Wine: _vsnprintf_l(NULL, INT_MAX, ...)).
        unsafe { vsnprintf_l(core::ptr::null_mut(), i32::MAX as usize, f, l, ap) }
    }
    pub unsafe fn vscwprintf_l(f: *const u16, l: *mut c_void, ap: *const c_void) -> Option<i32> {
        if !vmmate_crt::crt2::on() {
            return None;
        }
        // SAFETY: the export's contract (Wine: _vsnwprintf_l(NULL, INT_MAX, ...)).
        unsafe { vsnwprintf_l(core::ptr::null_mut(), i32::MAX as usize, f, l, ap) }
    }
    pub unsafe fn vsnprintf(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { fmt::msvcrt_vsnprintf(s, n, f, ap, &float_info) }
    }
    pub unsafe fn vsnprintf_l(
        s: *mut u8,
        n: usize,
        f: *const u8,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        // an explicit locale: floating point (its decimal point) is Wine's
        let fl: fmt::FloatSrc<'_> = &|| float_info_l(l);
        // SAFETY: the export's contract.
        unsafe { fmt::msvcrt_vsnprintf(s, n, f, ap, fl) }
    }
    pub unsafe fn vsprintf(s: *mut u8, f: *const u8, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: vsnprintf with INT_MAX).
        unsafe { fmt::msvcrt_vsnprintf(s, i32::MAX as usize, f, ap, &float_info) }
    }
    pub unsafe fn vscprintf(f: *const u8, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: _vsnprintf_l(NULL, INT_MAX, ...)).
        unsafe {
            fmt::msvcrt_vsnprintf(
                core::ptr::null_mut::<u8>(),
                i32::MAX as usize,
                f,
                ap,
                &float_info,
            )
        }
    }
    pub unsafe fn vsnwprintf(
        s: *mut u16,
        n: usize,
        f: *const u16,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { fmt::msvcrt_vsnprintf(s, n, f, ap, &float_info) }
    }
    pub unsafe fn vsnwprintf_l(
        s: *mut u16,
        n: usize,
        f: *const u16,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        let fl: fmt::FloatSrc<'_> = &|| float_info_l(l);
        // SAFETY: the export's contract.
        unsafe { fmt::msvcrt_vsnprintf(s, n, f, ap, fl) }
    }
    pub unsafe fn vswprintf(s: *mut u16, f: *const u16, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: _vsnwprintf with INT_MAX).
        unsafe { fmt::msvcrt_vsnprintf(s, i32::MAX as usize, f, ap, &float_info) }
    }
    pub unsafe fn vscwprintf(f: *const u16, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: _vsnwprintf(NULL, INT_MAX, ...)).
        unsafe {
            fmt::msvcrt_vsnprintf(
                core::ptr::null_mut::<u16>(),
                i32::MAX as usize,
                f,
                ap,
                &float_info,
            )
        }
    }
}
