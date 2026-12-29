// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-msvcr1x0/LICENSE)
//! vmmate's msvcr100.dll, msvcr110.dll, msvcr120.dll and vcruntime140.dll (see
//! docs/designs/crt-complete.md §7): vmmate-crt's families on each DLL's `_MSVCR_VER`
//! ([`vmmate_crt::vcrt::Ver`]), every other export Wine's (`<module>_wine.dll`). One crate per
//! module and face: `scripts/build-module.py <module> --crate vmmate-msvcr1x0` sets
//! `VMMATE_BUILD_MODULE` (build.rs). This DLL's own CRT imports are the toolchain's
//! (msvcrt.dll on the mingw targets), never this module.
//!
//! Switches: `VMMATE_VCRT=1|2` serves (read once at process attach; off, every export, the lean
//! ones included, goes to Wine's copy); `VMMATE_<MODULE>_WINE=export,...`, `VMMATE_<MODULE>_VERIFY`,
//! `VMMATE_MODSTATS` as every vmmate module.

// LLVM's loop-idiom pass must not turn the CRT's own loops into calls to memset/memcpy/strlen/wcslen:
// in this DLL those names are our exports, so the call recurses.
// scripts/build-module.py must build these modules with -disable-loop-idiom-all (its NO_LOOP_IDIOM
// list) and check_crt_calls, as msvcrt and ucrtbase.
// scripts/crt-linux-wt.sh already builds every face with the flag.

#[cfg(windows)]
use core::ffi::c_void;
#[cfg(all(windows, not(vcrt_module = "vcruntime140")))]
use vmmate_crt::imp::Cmp;

/// The module this build serves.
#[cfg(vcrt_module = "msvcr100")]
pub const MODULE: &str = "msvcr100";
#[cfg(vcrt_module = "msvcr110")]
pub const MODULE: &str = "msvcr110";
#[cfg(vcrt_module = "msvcr120")]
pub const MODULE: &str = "msvcr120";
#[cfg(vcrt_module = "vcruntime140")]
pub const MODULE: &str = "vcruntime140";

/// The exports of msvcr100, msvcr110 and msvcr120: vmmate-crt's common list (`crt_exports!`) plus
/// the printf family and `strncmp` in this version's form, then the module's own extras.
#[cfg(all(windows, not(vcrt_module = "vcruntime140")))]
macro_rules! msvcr_face {
    ($name:literal $(; $($more:tt)*)?) => {
        vmmate_crt::crt_exports!(MSVCR = $name, vcrt;
            #[lean] fn strncmp(a: *const u8, b: *const u8, n: usize) -> i32 => face::strncmp;
            #[lean] fn _vsnprintf(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> i32 => face::vsnprintf;
            #[lean] fn _vsnprintf_l(s: *mut u8, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> i32 => face::vsnprintf_l;
            #[lean] fn vsprintf(s: *mut u8, f: *const u8, ap: *const c_void) -> i32 => face::vsprintf;
            #[lean] fn _vscprintf(f: *const u8, ap: *const c_void) -> i32 => face::vscprintf;
            #[lean] fn _vsnwprintf(s: *mut u16, n: usize, f: *const u16, ap: *const c_void) -> i32 => face::vsnwprintf;
            #[lean] fn _vsnwprintf_l(s: *mut u16, n: usize, f: *const u16, l: *mut c_void, ap: *const c_void) -> i32 => face::vsnwprintf_l;
            #[lean] fn _vswprintf(s: *mut u16, f: *const u16, ap: *const c_void) -> i32 => face::vswprintf;
            #[lean] fn _vscwprintf(f: *const u16, ap: *const c_void) -> i32 => face::vscwprintf;
            fn _vsnprintf_s(s: *mut u8, z: usize, n: usize, f: *const u8, ap: *const c_void) -> i32 => face::vsnprintf_s;
            fn _vsnprintf_s_l(s: *mut u8, z: usize, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> i32 => face::vsnprintf_s_l;
            fn _vsnwprintf_s(s: *mut u16, z: usize, n: usize, f: *const u16, ap: *const c_void) -> i32 => face::vsnwprintf_s;
            fn _vsnwprintf_s_l(s: *mut u16, z: usize, n: usize, f: *const u16, l: *mut c_void, ap: *const c_void) -> i32 => face::vsnwprintf_s_l;
            fn vsprintf_s(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> i32 => face::vsprintf_s;
            fn _vscprintf_l(f: *const u8, l: *mut c_void, ap: *const c_void) -> i32 => face::vscprintf_l;
            fn _vscwprintf_l(f: *const u16, l: *mut c_void, ap: *const c_void) -> i32 => face::vscwprintf_l;
            fn _strftime_l(o: *mut u8, n: usize, f: *const u8, t: *const vmmate_crt::time::Tm, l: *mut c_void) -> usize => crt2_face::u_strftime_l;
            $($($more)*)?
        );

        /// This face's printf state.
        static STDIO: vmmate_crt::vcrt::stdio::Stdio = vmmate_crt::vcrt::stdio::Stdio::new(&MSVCR, $name);
    };
}

#[cfg(all(windows, vcrt_module = "msvcr100"))]
msvcr_face!("msvcr100");
#[cfg(all(windows, vcrt_module = "msvcr110"))]
msvcr_face!("msvcr110");
#[cfg(all(windows, vcrt_module = "msvcr120"))]
msvcr_face!("msvcr120";
    fn strtof(s: *const u8, e: *mut *mut u8) -> f32 => crt2_face::strtof;
    fn _strtof_l(s: *const u8, e: *mut *mut u8, l: *mut c_void) -> f32 => crt2_face::u_strtof_l;
    fn wcstof(s: *const u16, e: *mut *mut u16) -> f32 => crt2_face::wcstof;
    fn _wcstof_l(s: *const u16, e: *mut *mut u16, l: *mut c_void) -> f32 => crt2_face::u_wcstof_l;
    fn strtoll(s: *const u8, e: *mut *mut u8, b: i32) -> i64 => crt2_face::strtoll;
    fn _strtoll_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> i64 => crt2_face::u_strtoll_l;
    fn strtoull(s: *const u8, e: *mut *mut u8, b: i32) -> u64 => crt2_face::strtoull;
    fn _strtoull_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> u64 => crt2_face::u_strtoull_l;
    fn wcstoll(s: *const u16, e: *mut *mut u16, b: i32) -> i64 => crt2_face::wcstoll;
    fn _wcstoll_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> i64 => crt2_face::u_wcstoll_l;
    fn wcstoull(s: *const u16, e: *mut *mut u16, b: i32) -> u64 => crt2_face::wcstoull;
    fn _wcstoull_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> u64 => crt2_face::u_wcstoull_l;
    fn atoll(s: *const u8) -> i64 => crt2_face::atoll;
    fn _atoll_l(s: *const u8, l: *mut c_void) -> i64 => crt2_face::u_atoll_l;
    fn _wtoll(s: *const u16) -> i64 => crt2_face::u_wtoll;
    fn _wtoll_l(s: *const u16, l: *mut c_void) -> i64 => crt2_face::u_wtoll_l;
    fn exp2(x: f64) -> f64 => crt2_face::m_exp2;
    fn exp2f(x: f32) -> f32 => crt2_face::m_exp2f;
    fn log2(x: f64) -> f64 => crt2_face::m_log2;
    fn log2f(x: f32) -> f32 => crt2_face::m_log2f;
    fn cbrt(x: f64) -> f64 => crt2_face::m_cbrt;
    fn cbrtf(x: f32) -> f32 => crt2_face::m_cbrtf;
    fn trunc(x: f64) -> f64 => crt2_face::m_trunc;
    fn truncf(x: f32) -> f32 => crt2_face::m_truncf;
    fn round(x: f64) -> f64 => crt2_face::m_round;
    fn roundf(x: f32) -> f32 => crt2_face::m_roundf;
);

/// The msvcr faces' own entry points: `strncmp` in this version's form and the printf family on
/// [`STDIO`] (each declines while `VMMATE_VCRT` is off).
#[cfg(all(windows, not(vcrt_module = "vcruntime140")))]
mod face {
    #![allow(clippy::missing_safety_doc, reason = "each is its export's C contract")]
    use super::{MODULE, STDIO};
    use core::ffi::c_void;
    use vmmate_crt::imp;
    use vmmate_crt::vcrt::{self, Ver};

    /// i386 msvcr100 answers the byte difference, msvcr110 and msvcr120 -1/0/1 (string.c:3299).
    #[inline(always)]
    pub unsafe fn strncmp(a: *const u8, b: *const u8, n: usize) -> Option<i32> {
        if !vcrt::on() {
            return None;
        }
        // SAFETY: the caller's strings.
        unsafe {
            if Ver::of(MODULE).strncmp_sign() {
                imp::strncmp(a, b, n)
            } else {
                imp::msvcrt_strncmp(a, b, n)
            }
        }
    }
    pub unsafe fn vsnprintf(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { STDIO.vsnprintf(s, n, f, ap) }
    }
    pub unsafe fn vsnprintf_l(
        s: *mut u8,
        n: usize,
        f: *const u8,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { STDIO.vsnprintf_l(s, n, f, l, ap) }
    }
    pub unsafe fn vsprintf(s: *mut u8, f: *const u8, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: vsnprintf with INT_MAX).
        unsafe { STDIO.vsnprintf(s, i32::MAX as usize, f, ap) }
    }
    pub unsafe fn vscprintf(f: *const u8, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: _vsnprintf_l(NULL, INT_MAX, ...)).
        unsafe { STDIO.vsnprintf(core::ptr::null_mut::<u8>(), i32::MAX as usize, f, ap) }
    }
    pub unsafe fn vscprintf_l(f: *const u8, l: *mut c_void, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: _vsnprintf_l(NULL, INT_MAX, ...)).
        unsafe { STDIO.vsnprintf_l(core::ptr::null_mut::<u8>(), i32::MAX as usize, f, l, ap) }
    }
    pub unsafe fn vsnwprintf(
        s: *mut u16,
        n: usize,
        f: *const u16,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { STDIO.vsnprintf(s, n, f, ap) }
    }
    pub unsafe fn vsnwprintf_l(
        s: *mut u16,
        n: usize,
        f: *const u16,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { STDIO.vsnprintf_l(s, n, f, l, ap) }
    }
    pub unsafe fn vswprintf(s: *mut u16, f: *const u16, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: _vsnwprintf with INT_MAX).
        unsafe { STDIO.vsnprintf(s, i32::MAX as usize, f, ap) }
    }
    pub unsafe fn vscwprintf(f: *const u16, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: _vsnwprintf(NULL, INT_MAX, ...)).
        unsafe { STDIO.vsnprintf(core::ptr::null_mut::<u16>(), i32::MAX as usize, f, ap) }
    }
    pub unsafe fn vscwprintf_l(f: *const u16, l: *mut c_void, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: _vsnwprintf_l(NULL, INT_MAX, ...)).
        unsafe { STDIO.vsnprintf_l(core::ptr::null_mut::<u16>(), i32::MAX as usize, f, l, ap) }
    }
    pub unsafe fn vsnprintf_s(
        s: *mut u8,
        z: usize,
        n: usize,
        f: *const u8,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { STDIO.vsnprintf_s(s, z, n, f, core::ptr::null_mut(), ap) }
    }
    pub unsafe fn vsnprintf_s_l(
        s: *mut u8,
        z: usize,
        n: usize,
        f: *const u8,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { STDIO.vsnprintf_s(s, z, n, f, l, ap) }
    }
    pub unsafe fn vsnwprintf_s(
        s: *mut u16,
        z: usize,
        n: usize,
        f: *const u16,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { STDIO.vsnprintf_s(s, z, n, f, core::ptr::null_mut(), ap) }
    }
    pub unsafe fn vsnwprintf_s_l(
        s: *mut u16,
        z: usize,
        n: usize,
        f: *const u16,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { STDIO.vsnprintf_s(s, z, n, f, l, ap) }
    }
    pub unsafe fn vsprintf_s(s: *mut u8, n: usize, f: *const u8, ap: *const c_void) -> Option<i32> {
        // SAFETY: the export's contract (Wine: vsnprintf, wcs.c:1164).
        unsafe { STDIO.vsnprintf(s, n, f, ap) }
    }
}

// vcruntime140.dll: Wine forwards these to ucrtbase; served here directly so the module does not
// depend on the ucrtbase set (the C++ EH exports stay Wine's).
#[cfg(all(windows, vcrt_module = "vcruntime140"))]
vmmate_modrt::exports! {
    module VCRUNTIME = "vcruntime140", attach vmmate_crt::vcrt::attach, abi "C";
    #[lean] fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void => vcr::memcpy;
    #[lean] fn memmove(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void => vcr::memcpy;
    #[lean] fn memset(d: *mut c_void, c: i32, n: usize) -> *mut c_void => vcr::memset;
    #[lean] fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 => vcr::memcmp;
    #[lean] fn memchr(p: *const c_void, c: i32, n: usize) -> *mut c_void => vcr::memchr;
    #[lean] fn strchr(s: *const u8, c: i32) -> *mut u8 => vcr::strchr;
    #[lean] fn strrchr(s: *const u8, c: i32) -> *mut u8 => vcr::strrchr;
    #[lean] fn wcschr(s: *const u16, c: u16) -> *mut u16 => vcr::wcschr;
    #[lean] fn wcsrchr(s: *const u16, c: u16) -> *mut u16 => vcr::wcsrchr;
}

/// vcruntime140's entry points (each declines while `VMMATE_VCRT` is off, except inside a lookup of
/// Wine's copy: [`vcrt::serves`]).
#[cfg(all(windows, vcrt_module = "vcruntime140"))]
mod vcr {
    #![allow(clippy::missing_safety_doc, reason = "each is its export's C contract")]
    use core::ffi::c_void;
    use vmmate_crt::{imp, vcrt};

    #[inline(always)]
    pub unsafe fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> Option<*mut c_void> {
        if !vcrt::serves() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { imp::memcpy(d, s, n) }
    }
    #[inline(always)]
    pub unsafe fn memset(d: *mut c_void, c: i32, n: usize) -> Option<*mut c_void> {
        if !vcrt::serves() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { imp::memset(d, c, n) }
    }
    #[inline(always)]
    pub unsafe fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> Option<i32> {
        if !vcrt::serves() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { imp::memcmp(a, b, n) }
    }
    #[inline(always)]
    pub unsafe fn memchr(p: *const c_void, c: i32, n: usize) -> Option<*mut c_void> {
        if !vcrt::serves() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { imp::memchr(p, c, n) }
    }
    #[inline(always)]
    pub unsafe fn strchr(s: *const u8, c: i32) -> Option<*mut u8> {
        if !vcrt::serves() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { imp::strchr(s, c) }
    }
    #[inline(always)]
    pub unsafe fn strrchr(s: *const u8, c: i32) -> Option<*mut u8> {
        if !vcrt::serves() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { imp::strrchr(s, c) }
    }
    #[inline(always)]
    pub unsafe fn wcschr(s: *const u16, c: u16) -> Option<*mut u16> {
        if !vcrt::serves() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { imp::wcschr(s, c) }
    }
    #[inline(always)]
    pub unsafe fn wcsrchr(s: *const u16, c: u16) -> Option<*mut u16> {
        if !vcrt::serves() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { imp::wcsrchr(s, c) }
    }
}

#[cfg(test)]
mod tests {
    use vmmate_crt::vcrt::Ver;

    /// The module this build serves has the version its name says (build.rs's default: msvcr120).
    #[test]
    fn module_version() {
        let v = Ver::of(super::MODULE);
        match super::MODULE {
            "msvcr100" => assert_eq!(v, Ver::MSVCR100),
            "msvcr110" => assert_eq!(v, Ver::MSVCR110),
            "msvcr120" => assert_eq!(v, Ver::MSVCR120),
            "vcruntime140" => assert_eq!(v, Ver::UCRT),
            m => panic!("unknown module {m}"),
        }
    }
}
