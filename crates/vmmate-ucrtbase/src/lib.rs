// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ucrtbase/LICENSE)
//! vmmate's ucrtbase.dll: the exports of `vmmate_crt::crt_exports!` in Rust, the rest
//! Wine's (`ucrtbase_wine.dll`). Built per face by `scripts/build-module.py ucrtbase`, which also
//! points this DLL's own CRT imports (`api-ms-win-crt-*`) at `ucrtbase_wine.dll`: through the
//! API sets they would reach the front, i.e. this DLL.
//! Switches: `VMMATE_UCRTBASE_WINE=export,...`, `VMMATE_UCRTBASE_VERIFY`, `VMMATE_MODSTATS`.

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
vmmate_crt::crt_exports!(UCRTBASE = "ucrtbase";
    #[lean] fn strncmp(a: *const u8, b: *const u8, n: usize) -> i32 => imp::strncmp;
    #[lean] fn __stdio_common_vsprintf(o: u64, s: *mut u8, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> i32
        => stdio::common_vsprintf;
    #[lean] fn __stdio_common_vsprintf_s(o: u64, s: *mut u8, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> i32
        => stdio::common_vsprintf_s;
    #[lean] fn __stdio_common_vswprintf(o: u64, s: *mut u16, n: usize, f: *const u16, l: *mut c_void, ap: *const c_void) -> i32
        => stdio::common_vswprintf;
    fn __stdio_common_vsscanf(o: u64, s: *const u8, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> i32
        => crt2_face::common_vsscanf;
    fn __stdio_common_vswscanf(o: u64, s: *const u16, n: usize, f: *const u16, l: *mut c_void, ap: *const c_void) -> i32
        => crt2_face::common_vswscanf;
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
    fn hypot(x: f64, y: f64) -> f64 => crt2_face::m_hypot;
    fn __stdio_common_vsnprintf_s(o: u64, s: *mut u8, z: usize, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> i32
        => stdio::common_vsnprintf_s;
    fn __stdio_common_vsnwprintf_s(o: u64, s: *mut u16, z: usize, n: usize, f: *const u16, l: *mut c_void, ap: *const c_void) -> i32
        => stdio::common_vsnwprintf_s;
    fn _strftime_l(o: *mut u8, n: usize, f: *const u8, t: *const vmmate_crt::time::Tm, l: *mut c_void) -> usize => crt2_face::u_strftime_l;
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
);

/// The `__stdio_common_*` exports: vmmate_crt::fmt with this process's errno, invalid-parameter
/// handler, `%n` switch and (for sprintf_s formats only Wine serves) Wine's bounded writer, all
/// Wine's ucrtbase state (`ucrtbase_wine.dll`, the copy the app's other CRT calls reach).
#[cfg(windows)]
mod stdio {
    use super::UCRTBASE;
    use core::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vmmate_crt::fmt;

    /// One export of Wine's copy, resolved on first use (0: not yet, 1: absent). As
    /// `Module::wine_fn`, only a lookup outside another one is cached (a nested hit holds no
    /// reference to the copy being loaded).
    fn proc(cache: &AtomicUsize, name: &str) -> Option<usize> {
        match cache.load(Ordering::Acquire) {
            0 => {
                let a = UCRTBASE.wine_proc(name);
                if !vmmate_modrt::resolving() {
                    cache.store(a.unwrap_or(1), Ordering::Release);
                }
                a
            }
            1 => None,
            a => Some(a),
        }
    }

    /// `_VALIDATE_RETURN`: errno, then `_invalid_parameter_noinfo` (the app's handler, or Wine's
    /// non-continuable STATUS_INVALID_CRUNTIME_PARAMETER as on Windows).
    fn report(e: i32) {
        static IPM: AtomicUsize = AtomicUsize::new(0);
        set_errno(e);
        if let Some(a) = proc(&IPM, "_invalid_parameter_noinfo") {
            // SAFETY: ucrtbase's `void _invalid_parameter_noinfo(void)`.
            unsafe {
                let f: unsafe extern "C" fn() = core::mem::transmute(a);
                f();
            }
        }
    }

    /// errno alone (the conversion errors: no handler).
    fn set_errno(e: i32) {
        static ERRNO: AtomicUsize = AtomicUsize::new(0);
        if let Some(a) = proc(&ERRNO, "_errno") {
            // SAFETY: ucrtbase's `int *_errno(void)`.
            unsafe {
                let f: unsafe extern "C" fn() -> *mut i32 = core::mem::transmute(a);
                *f() = e;
            }
        }
    }

    /// `localeconv()->decimal_point[0]` (ASCII only) of the thread locale, or of an explicit
    /// `_locale_t` (`l`) under `VMMATE_CRT2` (without it floating point is then Wine's).
    fn float_info(l: *mut c_void) -> Option<fmt::FloatInfo> {
        static LC: AtomicUsize = AtomicUsize::new(0);
        if !l.is_null() {
            if !vmmate_crt::crt2::on() {
                return None;
            }
            // SAFETY: the caller's locale object of this face's Wine copy.
            let dp = unsafe { vmmate_crt::crt2::object_decimal_point(l, true)? };
            return (dp < 0x80).then_some(fmt::FloatInfo {
                decimal_point: dp,
                three_digit_exp: false,
            });
        }
        let lc = proc(&LC, "localeconv")?;
        // SAFETY: ucrtbase's `struct lconv *localeconv(void)` (decimal_point is the first field).
        unsafe {
            let lc: unsafe extern "C" fn() -> *const *const u8 = core::mem::transmute(lc);
            let p = lc();
            if p.is_null() || (*p).is_null() {
                return None;
            }
            let dp = **p;
            (dp != 0 && dp < 0x80).then_some(fmt::FloatInfo {
                decimal_point: dp,
                three_digit_exp: false,
            })
        }
    }

    fn count_output() -> bool {
        static GET: AtomicUsize = AtomicUsize::new(0);
        proc(&GET, "_get_printf_count_output").is_some_and(|a| {
            // SAFETY: ucrtbase's `int _get_printf_count_output(void)`.
            unsafe {
                let f: unsafe extern "C" fn() -> i32 = core::mem::transmute(a);
                f() != 0
            }
        })
    }

    /// `VMMATE_CRT2`: Wine's `vsnprintf_s_l_opt` / `vsnwprintf_s_l_opt`.
    pub unsafe fn common_vsnprintf_s(
        o: u64,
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
        let d = fmt::Dialect::Ucrt(o & fmt::UCRT_MASK);
        // SAFETY: the export's contract.
        unsafe { fmt::vsnprintf_s(s, size, count, f, ap, d, &report, &|| float_info(l)) }
    }

    pub unsafe fn common_vsnwprintf_s(
        o: u64,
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
        let d = fmt::Dialect::Ucrt(o & fmt::UCRT_MASK);
        // SAFETY: the export's contract.
        unsafe { fmt::vsnprintf_s(s, size, count, f, ap, d, &report, &|| float_info(l)) }
    }

    pub unsafe fn common_vsprintf(
        o: u64,
        s: *mut u8,
        n: usize,
        f: *const u8,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { fmt::common_vsprintf(o, s, n, f, ap, &report, &|| float_info(l)) }
    }

    pub unsafe fn common_vswprintf(
        o: u64,
        s: *mut u16,
        n: usize,
        f: *const u16,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { fmt::common_vsprintf(o, s, n, f, ap, &report, &|| float_info(l)) }
    }

    pub unsafe fn common_vsprintf_s(
        o: u64,
        s: *mut u8,
        n: usize,
        f: *const u8,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        static C99: AtomicUsize = AtomicUsize::new(0);
        let wine = |opt: u64, count: usize| {
            let a = proc(&C99, "__stdio_common_vsprintf")?;
            // SAFETY: Wine's `__stdio_common_vsprintf` with the caller's buffer of `count`
            // bytes, format, locale and arguments.
            unsafe {
                let w: unsafe extern "C" fn(
                    u64,
                    *mut u8,
                    usize,
                    *const u8,
                    *mut c_void,
                    *const c_void,
                ) -> i32 = core::mem::transmute(a);
                Some(w(opt, s, count, f, l, ap))
            }
        };
        let env = fmt::SafeEnv {
            report: &report,
            errno: &set_errno,
            count_output: &count_output,
            wine_c99: &wine,
            float: &|| float_info(l),
        };
        // SAFETY: the export's contract.
        unsafe { fmt::common_vsprintf_s(o, s, n, f, ap, &env) }
    }
}
