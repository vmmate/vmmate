// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! vmmate's C runtime (docs/designs/wine-exit.md §9): the Windows CRTs' functions in
//! portable Rust, served on the native faces (aarch64 and ARM64EC: x64 apps call it without
//! translation) as `ucrtbase.dll` and `msvcrt.dll` through the module harness
//! (crates/vmmate-modrt, scripts/build-module.py; face crates `vmmate-ucrtbase`,
//! `vmmate-msvcrt`). Every export not listed in [`crt_exports!`] forwards to Wine's copy, and
//! every call these functions decline goes there too.
//!
//! i386 apps reach the same families natively through the emulator's export binding instead
//! (crates/vmmate-xtajit `ndll`/`ncrt`, docs/designs/native-dlls.md): a translated i386 Rust
//! build would be slower than Wine's i386 code bound natively.
//!
//! Phase 1 (this crate): memory (`memcpy`, `memmove`, `memset`, `memcmp`, `memchr`), string
//! scanning and comparison (`strlen`, `strcmp`, `strncmp`, `wcslen`, `wcscmp`, `wcsncmp`,
//! `wcschr`; by the wine-share profile then `strchr`, `strrchr`, `wcsrchr`, `strcpy`,
//! `wcscpy`), the case-insensitive family (`_stricmp`, `_strnicmp` and their `_l` forms: ASCII
//! in every locale, else declined to Wine; `_wcsicmp`, `_wcsnicmp` and their `_l` forms in every
//! locale: 'A'..'Z' only in "C", the NLS default case table [`casemap`] in any other, as Wine's
//! `_towlower_l`) and `bsearch`. Heap (`malloc` & co.) stays Wine's: the CRT heap is `HeapAlloc` on the
//! process heap, apps free CRT blocks with `HeapFree` and the reverse, so it moves with the
//! process heap (RtlAllocateHeap in Rust), not before it.

// LLVM's loop-idiom pass must not turn the CRT's own loops into calls to memset/memcpy/strlen/wcslen:
// in this DLL those names are our exports, so the call recurses.
// scripts/build-module.py builds the CRT modules with -disable-loop-idiom-all and refuses a DLL whose
// exported mem/str/wcs functions call themselves (check_crt_calls). Not #![no_builtins]: a
// no_builtins crate is left out of the fat LTO and its references into it fail to link.

pub mod casemap;
pub mod crt2;
pub mod fmt;
pub mod math;
pub mod mem;
pub mod num;
pub mod scan;
pub mod sort;
pub mod str;
pub mod time;
pub mod vcrt;

/// `bsearch(key, base, n, size, compare)`: Wine's and the C standard's binary search with the
/// same probe order (the middle `min + (max - min) / 2`), so a comparator with side effects and
/// a table with duplicate keys see the same calls and answer. None (decline) for `size` 0 or a
/// NULL comparator (the invalid-parameter handler's business: the exports check first,
/// [`imp::bsearch_checked`]).
///
/// # Safety
/// `base` holds `n` elements of `size` bytes; `compare` is a C comparator.
pub unsafe fn bsearch(
    key: *const core::ffi::c_void,
    base: *const core::ffi::c_void,
    n: usize,
    size: usize,
    compare: Option<
        unsafe extern "C" fn(*const core::ffi::c_void, *const core::ffi::c_void) -> i32,
    >,
) -> Option<*mut core::ffi::c_void> {
    let cmp = compare?;
    if size == 0 {
        return None;
    }
    let (mut min, mut max) = (0isize, n as isize - 1);
    while min <= max {
        let cur = min + (max - min) / 2;
        let p = (base as *const u8).wrapping_add(cur as usize * size);
        // SAFETY: an element of the caller's table, handed to the caller's comparator.
        let r = unsafe { cmp(key, p.cast()) };
        if r == 0 {
            return Some(p as *mut _);
        }
        if r < 0 {
            max = cur - 1;
        } else {
            min = cur + 1;
        }
    }
    Some(core::ptr::null_mut())
}

/// The exports both CRT faces serve, for `vmmate_modrt::exports!` (the face crates name the
/// module). msvcrt.dll and ucrtbase.dll answer alike on 64-bit (Wine's `_WIN64` paths).
///
/// `crt_exports!(M = "msvcr120", vcrt; ...)` is a face of [`vcrt`]: its attach
/// hook reads `VMMATE_VCRT`, and every export, the lean ones included, declines to Wine's copy
/// while that switch is off. The other faces' phase-1 exports have no switch (the gate is `true`).
#[macro_export]
macro_rules! crt_exports {
    (@face $m:ident = $name:literal, attach $att:path, gate $gate:expr $(; $($extra:tt)*)?) => {
        /// The phase-1 exports behind this face's gate (none for msvcrt.dll and ucrtbase.dll).
        #[allow(clippy::missing_safety_doc, reason = "each is its export's C contract")]
        mod p1 {
            use core::ffi::c_void;
            use $crate::imp;

            #[inline(always)]
            pub fn on() -> bool {
                $gate
            }
            #[inline(always)]
            pub unsafe fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> Option<*mut c_void> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::memcpy(d, s, n) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn memset(d: *mut c_void, c: i32, n: usize) -> Option<*mut c_void> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::memset(d, c, n) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> Option<i32> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::memcmp(a, b, n) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn strlen(s: *const u8) -> Option<usize> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::strlen(s) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn wcslen(s: *const u16) -> Option<usize> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::wcslen(s) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn memchr(p: *const c_void, c: i32, n: usize) -> Option<*mut c_void> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::memchr(p, c, n) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn strcmp(a: *const u8, b: *const u8) -> Option<i32> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::strcmp(a, b) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn wcscmp(a: *const u16, b: *const u16) -> Option<i32> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::wcscmp(a, b) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn wcsncmp(a: *const u16, b: *const u16, n: usize) -> Option<i32> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::wcsncmp(a, b, n) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn wcschr(s: *const u16, c: u16) -> Option<*mut u16> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::wcschr(s, c) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn strchr(s: *const u8, c: i32) -> Option<*mut u8> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::strchr(s, c) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn strrchr(s: *const u8, c: i32) -> Option<*mut u8> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::strrchr(s, c) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn wcsrchr(s: *const u16, c: u16) -> Option<*mut u16> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::wcsrchr(s, c) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn strcpy(d: *mut u8, s: *const u8) -> Option<*mut u8> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::strcpy(d, s) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn wcscpy(d: *mut u16, s: *const u16) -> Option<*mut u16> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::wcscpy(d, s) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn stricmp(a: *const u8, b: *const u8) -> Option<i32> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::stricmp(a, b) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn strnicmp(a: *const u8, b: *const u8, n: usize) -> Option<i32> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::strnicmp(a, b, n) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn stricmp_l(a: *const u8, b: *const u8, l: *mut c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::stricmp_l(a, b, l) } } else { None }
            }
            #[inline(always)]
            pub unsafe fn strnicmp_l(a: *const u8, b: *const u8, n: usize, l: *mut c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                if on() { unsafe { imp::strnicmp_l(a, b, n, l) } } else { None }
            }
        }

        vmmate_modrt::exports! {
            module $m = $name, attach $att, abi "C";
            #[lean] fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void => p1::memcpy;
            #[lean] fn memmove(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void => p1::memcpy;
            #[lean] fn memset(d: *mut c_void, c: i32, n: usize) -> *mut c_void => p1::memset;
            #[lean] fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 => p1::memcmp;
            #[lean] fn strlen(s: *const u8) -> usize => p1::strlen;
            #[lean] fn wcslen(s: *const u16) -> usize => p1::wcslen;
            #[lean] fn memchr(p: *const c_void, c: i32, n: usize) -> *mut c_void => p1::memchr;
            #[lean] fn strcmp(a: *const u8, b: *const u8) -> i32 => p1::strcmp;
            #[lean] fn wcscmp(a: *const u16, b: *const u16) -> i32 => p1::wcscmp;
            #[lean] fn wcsncmp(a: *const u16, b: *const u16, n: usize) -> i32 => p1::wcsncmp;
            #[lean] fn wcschr(s: *const u16, c: u16) -> *mut u16 => p1::wcschr;
            #[lean] fn strchr(s: *const u8, c: i32) -> *mut u8 => p1::strchr;
            #[lean] fn strrchr(s: *const u8, c: i32) -> *mut u8 => p1::strrchr;
            #[lean] fn wcsrchr(s: *const u16, c: u16) -> *mut u16 => p1::wcsrchr;
            #[lean] fn strcpy(d: *mut u8, s: *const u8) -> *mut u8 => p1::strcpy;
            #[lean] fn wcscpy(d: *mut u16, s: *const u16) -> *mut u16 => p1::wcscpy;
            fn _stricmp(a: *const u8, b: *const u8) -> i32 => p1::stricmp;
            fn _strnicmp(a: *const u8, b: *const u8, n: usize) -> i32 => p1::strnicmp;
            fn _stricmp_l(a: *const u8, b: *const u8, l: *mut c_void) -> i32 => p1::stricmp_l;
            fn _strnicmp_l(a: *const u8, b: *const u8, n: usize, l: *mut c_void) -> i32 => p1::strnicmp_l;
            fn _wcsicmp(a: *const u16, b: *const u16) -> i32 => crt_face::wcsicmp;
            fn _wcsnicmp(a: *const u16, b: *const u16, n: usize) -> i32 => crt_face::wcsnicmp;
            fn _wcsicmp_l(a: *const u16, b: *const u16, l: *mut c_void) -> i32 => crt_face::wcsicmp_l;
            fn _wcsnicmp_l(a: *const u16, b: *const u16, n: usize, l: *mut c_void) -> i32 => crt_face::wcsnicmp_l;
            #[lean] fn bsearch(k: *const c_void, b: *const c_void, n: usize, s: usize, c: Option<Cmp>) -> *mut c_void
                => crt_face::bsearch;
            fn strtod(s: *const u8, e: *mut *mut u8) -> f64 => crt2_face::strtod;
            fn _strtod_l(s: *const u8, e: *mut *mut u8, l: *mut c_void) -> f64 => crt2_face::u_strtod_l;
            fn atof(s: *const u8) -> f64 => crt2_face::atof;
            fn _atof_l(s: *const u8, l: *mut c_void) -> f64 => crt2_face::u_atof_l;
            fn wcstod(s: *const u16, e: *mut *mut u16) -> f64 => crt2_face::wcstod;
            fn _wcstod_l(s: *const u16, e: *mut *mut u16, l: *mut c_void) -> f64 => crt2_face::u_wcstod_l;
            fn _wtof(s: *const u16) -> f64 => crt2_face::u_wtof;
            fn _wtof_l(s: *const u16, l: *mut c_void) -> f64 => crt2_face::u_wtof_l;
            fn strtol(s: *const u8, e: *mut *mut u8, b: i32) -> i32 => crt2_face::strtol;
            fn _strtol_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> i32 => crt2_face::u_strtol_l;
            fn strtoul(s: *const u8, e: *mut *mut u8, b: i32) -> u32 => crt2_face::strtoul;
            fn _strtoul_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> u32 => crt2_face::u_strtoul_l;
            fn _strtoi64(s: *const u8, e: *mut *mut u8, b: i32) -> i64 => crt2_face::u_strtoi64;
            fn _strtoi64_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> i64 => crt2_face::u_strtoi64_l;
            fn _strtoui64(s: *const u8, e: *mut *mut u8, b: i32) -> u64 => crt2_face::u_strtoui64;
            fn _strtoui64_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> u64 => crt2_face::u_strtoui64_l;
            fn atoi(s: *const u8) -> i32 => crt2_face::atoi;
            fn _atoi_l(s: *const u8, l: *mut c_void) -> i32 => crt2_face::u_atoi_l;
            fn atol(s: *const u8) -> i32 => crt2_face::atol;
            fn _atol_l(s: *const u8, l: *mut c_void) -> i32 => crt2_face::u_atol_l;
            fn _atoi64(s: *const u8) -> i64 => crt2_face::u_atoi64;
            fn _atoi64_l(s: *const u8, l: *mut c_void) -> i64 => crt2_face::u_atoi64_l;
            fn wcstol(s: *const u16, e: *mut *mut u16, b: i32) -> i32 => crt2_face::wcstol;
            fn _wcstol_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> i32 => crt2_face::u_wcstol_l;
            fn wcstoul(s: *const u16, e: *mut *mut u16, b: i32) -> u32 => crt2_face::wcstoul;
            fn _wcstoul_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> u32 => crt2_face::u_wcstoul_l;
            fn _wcstoi64(s: *const u16, e: *mut *mut u16, b: i32) -> i64 => crt2_face::u_wcstoi64;
            fn _wcstoi64_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> i64 => crt2_face::u_wcstoi64_l;
            fn _wcstoui64(s: *const u16, e: *mut *mut u16, b: i32) -> u64 => crt2_face::u_wcstoui64;
            fn _wcstoui64_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> u64 => crt2_face::u_wcstoui64_l;
            fn _wtoi(s: *const u16) -> i32 => crt2_face::u_wtoi;
            fn _wtoi_l(s: *const u16, l: *mut c_void) -> i32 => crt2_face::u_wtoi_l;
            fn _wtol(s: *const u16) -> i32 => crt2_face::u_wtol;
            fn _wtol_l(s: *const u16, l: *mut c_void) -> i32 => crt2_face::u_wtol_l;
            fn _wtoi64(s: *const u16) -> i64 => crt2_face::u_wtoi64;
            fn _wtoi64_l(s: *const u16, l: *mut c_void) -> i64 => crt2_face::u_wtoi64_l;
            fn qsort(b: *mut c_void, n: usize, s: usize, c: Option<$crate::crt2::Cmp>) -> () => $crate::crt2::qsort;
            fn qsort_s(b: *mut c_void, n: usize, s: usize, c: Option<$crate::crt2::CmpS>, x: *mut c_void) -> () => $crate::crt2::qsort_s;
            fn bsearch_s(k: *const c_void, b: *const c_void, n: usize, s: usize, c: Option<$crate::crt2::CmpS>, x: *mut c_void) -> *mut c_void => $crate::crt2::bsearch_s;
            fn strftime(o: *mut u8, n: usize, f: *const u8, t: *const $crate::time::Tm) -> usize => crt2_face::strftime;
            fn wcsftime(o: *mut u16, n: usize, f: *const u16, t: *const $crate::time::Tm) -> usize => crt2_face::wcsftime;
            fn _wcsftime_l(o: *mut u16, n: usize, f: *const u16, t: *const $crate::time::Tm, l: *mut c_void) -> usize => crt2_face::u_wcsftime_l;
            fn _gmtime64_s(r: *mut $crate::time::Tm, t: *const i64) -> i32 => crt2_face::u_gmtime64_s;
            fn _gmtime32_s(r: *mut $crate::time::Tm, t: *const i32) -> i32 => crt2_face::u_gmtime32_s;
            fn _mkgmtime64(t: *mut $crate::time::Tm) -> i64 => crt2_face::u_mkgmtime64;
            fn sin(x: f64) -> f64 => crt2_face::m_sin;
            #[not_i386] fn sinf(x: f32) -> f32 => crt2_face::m_sinf;
            fn cos(x: f64) -> f64 => crt2_face::m_cos;
            #[not_i386] fn cosf(x: f32) -> f32 => crt2_face::m_cosf;
            fn tan(x: f64) -> f64 => crt2_face::m_tan;
            #[not_i386] fn tanf(x: f32) -> f32 => crt2_face::m_tanf;
            fn asin(x: f64) -> f64 => crt2_face::m_asin;
            #[not_i386] fn asinf(x: f32) -> f32 => crt2_face::m_asinf;
            fn acos(x: f64) -> f64 => crt2_face::m_acos;
            #[not_i386] fn acosf(x: f32) -> f32 => crt2_face::m_acosf;
            fn atan(x: f64) -> f64 => crt2_face::m_atan;
            #[not_i386] fn atanf(x: f32) -> f32 => crt2_face::m_atanf;
            fn exp(x: f64) -> f64 => crt2_face::m_exp;
            #[not_i386] fn expf(x: f32) -> f32 => crt2_face::m_expf;
            fn log(x: f64) -> f64 => crt2_face::m_log;
            #[not_i386] fn logf(x: f32) -> f32 => crt2_face::m_logf;
            fn log10(x: f64) -> f64 => crt2_face::m_log10;
            #[not_i386] fn log10f(x: f32) -> f32 => crt2_face::m_log10f;
            fn sinh(x: f64) -> f64 => crt2_face::m_sinh;
            #[not_i386] fn sinhf(x: f32) -> f32 => crt2_face::m_sinhf;
            fn cosh(x: f64) -> f64 => crt2_face::m_cosh;
            #[not_i386] fn coshf(x: f32) -> f32 => crt2_face::m_coshf;
            fn tanh(x: f64) -> f64 => crt2_face::m_tanh;
            #[not_i386] fn tanhf(x: f32) -> f32 => crt2_face::m_tanhf;
            fn floor(x: f64) -> f64 => crt2_face::m_floor;
            #[not_i386] fn floorf(x: f32) -> f32 => crt2_face::m_floorf;
            fn ceil(x: f64) -> f64 => crt2_face::m_ceil;
            #[not_i386] fn ceilf(x: f32) -> f32 => crt2_face::m_ceilf;
            fn sqrt(x: f64) -> f64 => crt2_face::m_sqrt;
            #[not_i386] fn sqrtf(x: f32) -> f32 => crt2_face::m_sqrtf;
            fn atan2(x: f64, y: f64) -> f64 => crt2_face::m_atan2;
            #[not_i386] fn atan2f(x: f32, y: f32) -> f32 => crt2_face::m_atan2f;
            fn pow(x: f64, y: f64) -> f64 => crt2_face::m_pow;
            #[not_i386] fn powf(x: f32, y: f32) -> f32 => crt2_face::m_powf;
            fn fmod(x: f64, y: f64) -> f64 => crt2_face::m_fmod;
            #[not_i386] fn fmodf(x: f32, y: f32) -> f32 => crt2_face::m_fmodf;
            fn _hypot(x: f64, y: f64) -> f64 => crt2_face::m_hypot;
            fn _hypotf(x: f32, y: f32) -> f32 => crt2_face::m_hypotf;
            fn _mkgmtime32(t: *mut $crate::time::Tm) -> i32 => crt2_face::u_mkgmtime32;
            $($($extra)*)?
        }

        /// The second-phase exports (`VMMATE_CRT2`): [`$crate::crt2`] with this face's
        /// Wine state.
        #[allow(dead_code, clippy::missing_safety_doc, reason = "msvcrt.dll exports a subset; each is its export's C contract")]
        mod crt2_face {
            use core::ffi::c_void;

            static FACE: $crate::crt2::Face = $crate::crt2::Face::new(&super::$m, $name);

            pub unsafe fn strftime(o: *mut u8, n: usize, f: *const u8, t: *const $crate::time::Tm) -> Option<usize> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strftime(&FACE, o, n, f, t, ::core::ptr::null_mut()) }
            }
            pub unsafe fn u_strftime_l(o: *mut u8, n: usize, f: *const u8, t: *const $crate::time::Tm, l: *mut c_void) -> Option<usize> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strftime(&FACE, o, n, f, t, l) }
            }
            pub unsafe fn wcsftime(o: *mut u16, n: usize, f: *const u16, t: *const $crate::time::Tm) -> Option<usize> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strftime(&FACE, o, n, f, t, ::core::ptr::null_mut()) }
            }
            pub unsafe fn u_wcsftime_l(o: *mut u16, n: usize, f: *const u16, t: *const $crate::time::Tm, l: *mut c_void) -> Option<usize> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strftime(&FACE, o, n, f, t, l) }
            }
            pub unsafe fn u_gmtime64_s(r: *mut $crate::time::Tm, t: *const i64) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::gmtime64_s(&FACE, r, t) }
            }
            pub unsafe fn u_gmtime32_s(r: *mut $crate::time::Tm, t: *const i32) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::gmtime32_s(&FACE, r, t) }
            }
            pub unsafe fn u_mkgmtime64(t: *mut $crate::time::Tm) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::mkgmtime64(&FACE, t) }
            }
            pub unsafe fn common_vsscanf(o: u64, s: *const u8, n: usize, f: *const u8, l: *mut c_void, ap: *const c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::common_vsscanf(&FACE, o, s, n, f, l, ap) }
            }
            pub unsafe fn common_vswscanf(o: u64, s: *const u16, n: usize, f: *const u16, l: *mut c_void, ap: *const c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::common_vsscanf(&FACE, o, s, n, f, l, ap) }
            }
            pub unsafe fn m_sin(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::sin(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_sinf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::sinf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_cos(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::cos(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_cosf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::cosf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_tan(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::tan(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_tanf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::tanf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_asin(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::asin(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_asinf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::asinf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_acos(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::acos(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_acosf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::acosf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_atan(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::atan(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_atanf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::atanf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_exp(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::exp(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_expf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::expf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_log(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::log(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_logf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::logf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_log10(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::log10(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_log10f(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::log10f(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_sinh(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::sinh(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_sinhf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::sinhf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_cosh(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::cosh(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_coshf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::coshf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_tanh(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::tanh(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_tanhf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::tanhf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_floor(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::floor(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_floorf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::floorf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_ceil(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::ceil(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_ceilf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::ceilf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_sqrt(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::sqrt(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_sqrtf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::sqrtf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_atan2(x: f64, y: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::atan2(x, y, FACE.ver.c99_math())
            }
            pub unsafe fn m_atan2f(x: f32, y: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::atan2f(x, y, FACE.ver.c99_math())
            }
            pub unsafe fn m_pow(x: f64, y: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::pow(x, y, FACE.ver.c99_math())
            }
            pub unsafe fn m_powf(x: f32, y: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::powf(x, y, FACE.ver.c99_math())
            }
            pub unsafe fn m_fmod(x: f64, y: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::fmod(x, y, FACE.ver.c99_math())
            }
            pub unsafe fn m_fmodf(x: f32, y: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::fmodf(x, y, FACE.ver.c99_math())
            }
            pub unsafe fn m_hypot(x: f64, y: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::hypot(x, y, FACE.ver.c99_math())
            }
            pub unsafe fn m_hypotf(x: f32, y: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::hypotf(x, y, FACE.ver.c99_math())
            }
            pub unsafe fn m_exp2(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::exp2(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_exp2f(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::exp2f(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_log2(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::log2(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_log2f(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::log2f(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_cbrt(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::cbrt(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_cbrtf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::cbrtf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_trunc(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::trunc(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_truncf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::truncf(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_round(x: f64) -> Option<f64> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::round(x, FACE.ver.c99_math())
            }
            pub unsafe fn m_roundf(x: f32) -> Option<f32> {
                if !$crate::crt2::on() {
                    return None;
                }
                $crate::math::roundf(x, FACE.ver.c99_math())
            }
            pub unsafe fn u_mkgmtime32(t: *mut $crate::time::Tm) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::mkgmtime32(&FACE, t) }
            }

            pub unsafe fn strtod(s: *const u8, e: *mut *mut u8) -> Option<f64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtod(&FACE, s, e, ::core::ptr::null_mut()) }
            }
            pub unsafe fn u_strtod_l(s: *const u8, e: *mut *mut u8, l: *mut c_void) -> Option<f64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtod(&FACE, s, e, l) }
            }
            pub unsafe fn atof(s: *const u8) -> Option<f64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtod(&FACE, s, ::core::ptr::null_mut(), ::core::ptr::null_mut()) }
            }
            pub unsafe fn u_atof_l(s: *const u8, l: *mut c_void) -> Option<f64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtod(&FACE, s, ::core::ptr::null_mut(), l) }
            }
            pub unsafe fn wcstod(s: *const u16, e: *mut *mut u16) -> Option<f64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtod(&FACE, s, e, ::core::ptr::null_mut()) }
            }
            pub unsafe fn u_wcstod_l(s: *const u16, e: *mut *mut u16, l: *mut c_void) -> Option<f64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtod(&FACE, s, e, l) }
            }
            pub unsafe fn u_wtof(s: *const u16) -> Option<f64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtod(&FACE, s, ::core::ptr::null_mut(), ::core::ptr::null_mut()) }
            }
            pub unsafe fn u_wtof_l(s: *const u16, l: *mut c_void) -> Option<f64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtod(&FACE, s, ::core::ptr::null_mut(), l) }
            }
            pub unsafe fn strtof(s: *const u8, e: *mut *mut u8) -> Option<f32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtof(&FACE, s, e, ::core::ptr::null_mut()) }
            }
            pub unsafe fn u_strtof_l(s: *const u8, e: *mut *mut u8, l: *mut c_void) -> Option<f32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtof(&FACE, s, e, l) }
            }
            pub unsafe fn wcstof(s: *const u16, e: *mut *mut u16) -> Option<f32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtof(&FACE, s, e, ::core::ptr::null_mut()) }
            }
            pub unsafe fn u_wcstof_l(s: *const u16, e: *mut *mut u16, l: *mut c_void) -> Option<f32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtof(&FACE, s, e, l) }
            }
            pub unsafe fn strtol(s: *const u8, e: *mut *mut u8, b: i32) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::Long) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_strtol_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::Long) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn strtoul(s: *const u8, e: *mut *mut u8, b: i32) -> Option<u32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::ULong) }.map(|v| v as u32)
            }
            pub unsafe fn u_strtoul_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> Option<u32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::ULong) }.map(|v| v as u32)
            }
            pub unsafe fn u_strtoi64(s: *const u8, e: *mut *mut u8, b: i32) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_strtoi64_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_strtoui64(s: *const u8, e: *mut *mut u8, b: i32) -> Option<u64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::U64) }.map(|v| v)
            }
            pub unsafe fn u_strtoui64_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> Option<u64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::U64) }.map(|v| v)
            }
            pub unsafe fn atoi(s: *const u8) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, ::core::ptr::null_mut(), if FACE.ver.own_atoi() { $crate::crt2::Int::MsvcrtAtoi } else { $crate::crt2::Int::Int }) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_atoi_l(s: *const u8, l: *mut c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, l, $crate::crt2::Int::Int) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn atol(s: *const u8) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, ::core::ptr::null_mut(), if FACE.ver.own_atoi() { $crate::crt2::Int::MsvcrtAtoi } else { $crate::crt2::Int::Long }) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_atol_l(s: *const u8, l: *mut c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, l, $crate::crt2::Int::Long) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_atoi64(s: *const u8) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, ::core::ptr::null_mut(), $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_atoi64_l(s: *const u8, l: *mut c_void) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, l, $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn wcstol(s: *const u16, e: *mut *mut u16, b: i32) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::Long) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_wcstol_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::Long) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn wcstoul(s: *const u16, e: *mut *mut u16, b: i32) -> Option<u32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::ULong) }.map(|v| v as u32)
            }
            pub unsafe fn u_wcstoul_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> Option<u32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::ULong) }.map(|v| v as u32)
            }
            pub unsafe fn u_wcstoi64(s: *const u16, e: *mut *mut u16, b: i32) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_wcstoi64_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_wcstoui64(s: *const u16, e: *mut *mut u16, b: i32) -> Option<u64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::U64) }.map(|v| v)
            }
            pub unsafe fn u_wcstoui64_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> Option<u64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::U64) }.map(|v| v)
            }
            pub unsafe fn u_wtoi(s: *const u16) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, ::core::ptr::null_mut(), $crate::crt2::Int::Int) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_wtoi_l(s: *const u16, l: *mut c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, l, $crate::crt2::Int::Int) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_wtol(s: *const u16) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, ::core::ptr::null_mut(), $crate::crt2::Int::Long) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_wtol_l(s: *const u16, l: *mut c_void) -> Option<i32> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, l, $crate::crt2::Int::Long) }.map(|v| v as u32 as i32)
            }
            pub unsafe fn u_wtoi64(s: *const u16) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, ::core::ptr::null_mut(), $crate::crt2::Int::Wtoi64) }.map(|v| v as i64)
            }
            pub unsafe fn u_wtoi64_l(s: *const u16, l: *mut c_void) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, l, $crate::crt2::Int::Wtoi64) }.map(|v| v as i64)
            }
            pub unsafe fn strtoll(s: *const u8, e: *mut *mut u8, b: i32) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_strtoll_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn strtoull(s: *const u8, e: *mut *mut u8, b: i32) -> Option<u64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::U64) }.map(|v| v)
            }
            pub unsafe fn u_strtoull_l(s: *const u8, e: *mut *mut u8, b: i32, l: *mut c_void) -> Option<u64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::U64) }.map(|v| v)
            }
            pub unsafe fn wcstoll(s: *const u16, e: *mut *mut u16, b: i32) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_wcstoll_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn wcstoull(s: *const u16, e: *mut *mut u16, b: i32) -> Option<u64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, ::core::ptr::null_mut(), $crate::crt2::Int::U64) }.map(|v| v)
            }
            pub unsafe fn u_wcstoull_l(s: *const u16, e: *mut *mut u16, b: i32, l: *mut c_void) -> Option<u64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, e, b, l, $crate::crt2::Int::U64) }.map(|v| v)
            }
            pub unsafe fn atoll(s: *const u8) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, ::core::ptr::null_mut(), $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_atoll_l(s: *const u8, l: *mut c_void) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, l, $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_wtoll(s: *const u16) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, ::core::ptr::null_mut(), $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
            pub unsafe fn u_wtoll_l(s: *const u16, l: *mut c_void) -> Option<i64> {
                // SAFETY: the export's contract.
                unsafe { $crate::crt2::strtoi(&FACE, s, ::core::ptr::null_mut(), 10, l, $crate::crt2::Int::I64) }.map(|v| v as i64)
            }
        }

        /// The exports that report to this face's Wine copy (errno, the invalid-parameter
        /// handler).
        mod crt_face {
            use core::ffi::c_void;

            /// This face's Wine exports that tell the thread's LC_CTYPE (resolved on first use).
            static LOCALE: $crate::imp::LocaleProbe = $crate::imp::LocaleProbe::new();
            /// Where Wine's `threadlocinfo` of this DLL keeps `lc_handle`.
            const LC_HANDLE: usize = $crate::imp::lc_handle_offset($crate::imp::is_ucrt($name));

            #[allow(clippy::missing_safety_doc, reason = "the export's C contract")]
            pub unsafe fn wcsicmp(a: *const u16, b: *const u16) -> Option<i32> {
                // SAFETY: the caller's strings.
                unsafe { wcsnicmp(a, b, usize::MAX) }
            }
            #[allow(clippy::missing_safety_doc, reason = "the export's C contract")]
            pub unsafe fn wcsnicmp(a: *const u16, b: *const u16, n: usize) -> Option<i32> {
                if !super::p1::on() {
                    return None;
                }
                // SAFETY: the caller's strings.
                unsafe { $crate::str::wcsnicmp(a, b, n, || LOCALE.thread_fold(&super::$m)) }
            }
            #[allow(clippy::missing_safety_doc, reason = "the export's C contract")]
            pub unsafe fn wcsicmp_l(a: *const u16, b: *const u16, l: *mut c_void) -> Option<i32> {
                // SAFETY: the caller's strings and locale.
                unsafe { wcsnicmp_l(a, b, usize::MAX, l) }
            }
            #[allow(clippy::missing_safety_doc, reason = "the export's C contract")]
            pub unsafe fn wcsnicmp_l(
                a: *const u16,
                b: *const u16,
                n: usize,
                l: *mut c_void,
            ) -> Option<i32> {
                if !super::p1::on() {
                    return None;
                }
                // SAFETY: the caller's strings and locale (NULL: the thread's).
                unsafe {
                    $crate::str::wcsnicmp(a, b, n, || {
                        if l.is_null() {
                            LOCALE.thread_fold(&super::$m)
                        } else {
                            $crate::imp::locale_fold(l, LC_HANDLE)
                        }
                    })
                }
            }

            #[allow(clippy::missing_safety_doc, reason = "the export's C contract")]
            pub unsafe fn bsearch(
                k: *const c_void,
                b: *const c_void,
                n: usize,
                s: usize,
                c: Option<$crate::imp::Cmp>,
            ) -> Option<*mut c_void> {
                if !super::p1::on() {
                    return None;
                }
                // SAFETY: the caller's table and comparator.
                unsafe { $crate::imp::bsearch_checked(&super::$m, k, b, n, s, c) }
            }
        }
    };
    ($m:ident = $name:literal, vcrt $(; $($extra:tt)*)?) => {
        $crate::crt_exports!(@face $m = $name, attach $crate::vcrt::attach, gate $crate::vcrt::serves() $(; $($extra)*)?);
    };
    ($m:ident = $name:literal $(; $($extra:tt)*)?) => {
        $crate::crt_exports!(@face $m = $name, attach $crate::crt2::attach, gate true $(; $($extra)*)?);
    };
}

/// The implementations behind [`crt_exports!`] (Option: None declines to Wine's export).
pub mod imp {
    #![allow(clippy::missing_safety_doc, reason = "each is its export's C contract")]
    use crate::{mem, str};
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicUsize, Ordering};

    pub type Cmp = unsafe extern "C" fn(*const c_void, *const c_void) -> i32;

    pub unsafe fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> Option<*mut c_void> {
        // SAFETY: the caller's ranges.
        unsafe { mem::copy(d.cast(), s.cast(), n) };
        Some(d)
    }
    pub unsafe fn memset(d: *mut c_void, c: i32, n: usize) -> Option<*mut c_void> {
        // SAFETY: the caller's range.
        unsafe { mem::fill(d.cast(), c as u8, n) };
        Some(d)
    }
    pub unsafe fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> Option<i32> {
        // SAFETY: the caller's ranges.
        Some(unsafe { mem::compare(a.cast(), b.cast(), n) })
    }
    pub unsafe fn memchr(p: *const c_void, c: i32, n: usize) -> Option<*mut c_void> {
        // SAFETY: the caller's range.
        Some(unsafe { mem::find(p.cast(), c as u8, n) } as *mut c_void)
    }
    pub unsafe fn strlen(s: *const u8) -> Option<usize> {
        // SAFETY: the caller's string.
        Some(unsafe { str::strlen(s) })
    }
    pub unsafe fn wcslen(s: *const u16) -> Option<usize> {
        // SAFETY: the caller's string.
        Some(unsafe { str::wcslen(s) })
    }
    pub unsafe fn strcmp(a: *const u8, b: *const u8) -> Option<i32> {
        // SAFETY: the caller's strings.
        Some(unsafe { str::strcmp(a, b) })
    }
    pub unsafe fn strncmp(a: *const u8, b: *const u8, n: usize) -> Option<i32> {
        // SAFETY: the caller's strings.
        Some(unsafe { str::strncmp(a, b, n) })
    }
    /// msvcrt.dll's `strncmp`: on i386 the byte difference (Wine string.c, the non-`_WIN64` branch;
    /// msvcrt_string.c expects it), elsewhere -1/0/1.
    pub unsafe fn msvcrt_strncmp(a: *const u8, b: *const u8, n: usize) -> Option<i32> {
        // SAFETY: the caller's strings.
        Some(unsafe {
            if cfg!(target_arch = "x86") {
                str::strncmp_diff(a, b, n)
            } else {
                str::strncmp(a, b, n)
            }
        })
    }
    pub unsafe fn wcscmp(a: *const u16, b: *const u16) -> Option<i32> {
        // SAFETY: the caller's strings.
        Some(unsafe { str::wcsncmp(a, b, usize::MAX, false) })
    }
    pub unsafe fn wcsncmp(a: *const u16, b: *const u16, n: usize) -> Option<i32> {
        // SAFETY: the caller's strings.
        Some(unsafe { str::wcsncmp(a, b, n, true) })
    }
    pub unsafe fn wcschr(s: *const u16, c: u16) -> Option<*mut u16> {
        // SAFETY: the caller's string.
        Some(unsafe { str::wcschr(s, c) } as *mut u16)
    }
    pub unsafe fn strchr(s: *const u8, c: i32) -> Option<*mut u8> {
        // SAFETY: the caller's string.
        Some(unsafe { str::strchr(s, c as u8) } as *mut u8)
    }
    pub unsafe fn strrchr(s: *const u8, c: i32) -> Option<*mut u8> {
        // SAFETY: the caller's string.
        Some(unsafe { str::strrchr(s, c as u8) } as *mut u8)
    }
    pub unsafe fn wcsrchr(s: *const u16, c: u16) -> Option<*mut u16> {
        // SAFETY: the caller's string.
        Some(unsafe { str::wcsrchr(s, c) } as *mut u16)
    }
    /// The length, then one copy of the string with its terminator (memmove semantics: the
    /// in-place `strcpy(p, p + k)` some apps do gets the forward byte loop's answer).
    pub unsafe fn strcpy(d: *mut u8, s: *const u8) -> Option<*mut u8> {
        // SAFETY: the caller's string and a destination that holds it.
        unsafe { mem::copy(d, s, str::strlen(s) + 1) };
        Some(d)
    }
    pub unsafe fn wcscpy(d: *mut u16, s: *const u16) -> Option<*mut u16> {
        // SAFETY: as strcpy, in units.
        unsafe { mem::copy(d.cast(), s.cast(), 2 * (str::wcslen(s) + 1)) };
        Some(d)
    }
    pub unsafe fn stricmp(a: *const u8, b: *const u8) -> Option<i32> {
        // SAFETY: the caller's strings.
        unsafe { str::strnicmp(a, b, i32::MAX as usize) }
    }
    pub unsafe fn strnicmp(a: *const u8, b: *const u8, n: usize) -> Option<i32> {
        // SAFETY: the caller's strings.
        unsafe { str::strnicmp(a, b, n) }
    }
    pub unsafe fn stricmp_l(a: *const u8, b: *const u8, _l: *mut c_void) -> Option<i32> {
        // SAFETY: as stricmp (ASCII folds alike in every locale).
        unsafe { stricmp(a, b) }
    }
    pub unsafe fn strnicmp_l(a: *const u8, b: *const u8, n: usize, _l: *mut c_void) -> Option<i32> {
        // SAFETY: as strnicmp.
        unsafe { strnicmp(a, b, n) }
    }
    /// The Wine exports of one face that tell the thread's LC_CTYPE: msvcrt.dll's
    /// `___lc_handle_func` (the `lc_handle` array: 0 is "C"), else ucrtbase.dll's
    /// `___lc_locale_name_func` (the `lc_name` array: NULL is "C"; Wine sets a category's name and
    /// handle together). Each resolved once (0: not yet, 1: absent); as `Module::wine_fn`, only a
    /// lookup outside another one is cached.
    pub struct LocaleProbe {
        handle: AtomicUsize,
        name: AtomicUsize,
    }

    impl Default for LocaleProbe {
        fn default() -> Self {
            Self::new()
        }
    }

    impl LocaleProbe {
        pub const fn new() -> Self {
            Self {
                handle: AtomicUsize::new(0),
                name: AtomicUsize::new(0),
            }
        }

        fn proc(m: &vmmate_modrt::Module, cache: &AtomicUsize, name: &str) -> Option<usize> {
            match cache.load(Ordering::Acquire) {
                0 => {
                    let a = m.wine_proc(name);
                    if !vmmate_modrt::resolving() {
                        cache.store(a.unwrap_or(1), Ordering::Release);
                    }
                    a
                }
                1 => None,
                a => Some(a),
            }
        }

        /// The thread's LC_CTYPE fold (Wine's `get_locinfo()`, which also adopts a changed
        /// global locale); None (decline) when neither export is there.
        pub fn thread_fold(&self, m: &vmmate_modrt::Module) -> Option<str::WFold> {
            self.thread_c(m, LC_CTYPE).map(fold_of)
        }

        /// Whether category `cat` (`LC_CTYPE` 2, `LC_TIME` 5) of the thread's locale is "C";
        /// None (decline) when neither export is there.
        pub fn thread_c(&self, m: &vmmate_modrt::Module, cat: usize) -> Option<bool> {
            if let Some(f) = Self::proc(m, &self.handle, "___lc_handle_func") {
                // SAFETY: msvcrt's `LCID *___lc_handle_func(void)`: the thread locale's
                // lc_handle[6], alive while this thread does not change its locale.
                let h = unsafe {
                    let f: unsafe extern "C" fn() -> *const u32 = core::mem::transmute(f);
                    f()
                };
                if h.is_null() || cat > 5 {
                    return None;
                }
                // SAFETY: as above; cat < 6.
                return Some(unsafe { *h.add(cat) } == 0);
            }
            let f = Self::proc(m, &self.name, "___lc_locale_name_func")?;
            // SAFETY: ucrtbase's `wchar_t **___lc_locale_name_func(void)`: lc_name[6].
            let n = unsafe {
                let f: unsafe extern "C" fn() -> *const *const u16 = core::mem::transmute(f);
                f()
            };
            if n.is_null() || cat > 5 {
                return None;
            }
            // SAFETY: as above.
            Some(unsafe { (*n.add(cat)).is_null() })
        }
    }

    const LC_CTYPE: usize = 2;
    pub const LC_TIME: usize = 5;

    fn fold_of(c_locale: bool) -> str::WFold {
        if c_locale {
            str::WFold::Ascii
        } else {
            str::WFold::Nls
        }
    }

    /// Whether the face `name` is ucrtbase.dll (`_MSVCR_VER` 140), else msvcrt.dll (0).
    pub const fn is_ucrt(name: &str) -> bool {
        let (n, u) = (name.as_bytes(), b"ucrtbase");
        if n.len() != u.len() {
            return false;
        }
        let mut i = 0;
        while i < n.len() {
            if n[i] != u[i] {
                return false;
            }
            i += 1;
        }
        true
    }

    /// Where `threadlocinfo` keeps `lc_handle[6]` (corecrt.h): ucrtbase leads with `pctype`,
    /// `mb_cur_max` and `lc_codepage` (24 on 64-bit, 20 on i386), msvcrt.dll with `refcount`,
    /// `lc_codepage`, `lc_collate_cp` (12 on both).
    pub const fn lc_handle_offset(ucrt: bool) -> usize {
        if ucrt { size_of::<usize>() + 16 } else { 12 }
    }

    /// The LC_CTYPE fold of an `_l` function's locale (`_locale_t`: locinfo, mbcinfo), as Wine's
    /// `_towlower_l` reads it: `locinfo->lc_handle[LC_CTYPE]`, 0 is "C".
    ///
    /// # Safety
    /// `l` is a live `_locale_t` of this face's Wine copy.
    pub unsafe fn locale_fold(l: *mut c_void, lc_handle: usize) -> Option<str::WFold> {
        // SAFETY: the caller's locale object.
        unsafe { locale_c(l, lc_handle, LC_CTYPE) }.map(fold_of)
    }

    /// Whether category `cat` (< 6) of an `_l` function's locale is "C"
    /// (`locinfo->lc_handle[cat]` 0).
    ///
    /// # Safety
    /// As [`locale_fold`].
    pub unsafe fn locale_c(l: *mut c_void, lc_handle: usize, cat: usize) -> Option<bool> {
        if cat > 5 {
            return None;
        }
        // SAFETY: the caller's locale object and its locinfo.
        unsafe {
            let info = *(l as *const *const u8);
            if info.is_null() {
                return None;
            }
            let h = core::ptr::read_unaligned(info.add(lc_handle + 4 * cat).cast::<u32>());
            Some(h == 0)
        }
    }
    pub unsafe fn bsearch(
        k: *const c_void,
        b: *const c_void,
        n: usize,
        s: usize,
        c: Option<Cmp>,
    ) -> Option<*mut c_void> {
        // SAFETY: the caller's table and comparator.
        unsafe { crate::bsearch(k, b, n, s, c) }
    }

    /// `bsearch` with Microsoft's parameter checks, in the UCRT's order (bsearch.cpp's
    /// `_VALIDATE_RETURN`s): a NULL base with elements, a zero size, a NULL comparator are
    /// EINVAL, the invalid-parameter handler and NULL. Wine checks only the size and, wrapping
    /// the comparator for bsearch_s, calls a NULL one (a crash).
    pub unsafe fn bsearch_checked(
        m: &vmmate_modrt::Module,
        k: *const c_void,
        b: *const c_void,
        n: usize,
        s: usize,
        c: Option<Cmp>,
    ) -> Option<*mut c_void> {
        if (b.is_null() && n != 0) || s == 0 || c.is_none() {
            invalid_parameter(m, EINVAL);
            return Some(core::ptr::null_mut());
        }
        // SAFETY: the caller's table and comparator.
        unsafe { crate::bsearch(k, b, n, s, c) }
    }

    const EINVAL: i32 = 22;

    /// Wine's `MSVCRT_INVALID_PMT`: `*_errno() = e`, then `_invalid_parameter(NULL, NULL, NULL,
    /// 0, 0)` of the face's Wine copy (msvcrt.dll), or `_invalid_parameter_noinfo()` (ucrtbase.dll
    /// exports only that): the app's handler, without one Wine's default.
    pub fn invalid_parameter(m: &vmmate_modrt::Module, e: i32) {
        type Ip = unsafe extern "C" fn(*const u16, *const u16, *const u16, u32, usize);
        if let Some(a) = m.wine_proc("_errno") {
            // SAFETY: the CRTs' `int *_errno(void)`.
            unsafe {
                let f: unsafe extern "C" fn() -> *mut i32 = core::mem::transmute(a);
                *f() = e;
            }
        }
        if let Some(a) = m.wine_proc("_invalid_parameter") {
            // SAFETY: the CRTs' `void _invalid_parameter(const wchar_t *, const wchar_t *,
            // const wchar_t *, unsigned int, uintptr_t)`.
            unsafe {
                let f: Ip = core::mem::transmute(a);
                f(
                    core::ptr::null(),
                    core::ptr::null(),
                    core::ptr::null(),
                    0,
                    0,
                );
            }
        } else if let Some(a) = m.wine_proc("_invalid_parameter_noinfo") {
            // SAFETY: ucrtbase's `void _invalid_parameter_noinfo(void)`.
            unsafe {
                let f: unsafe extern "C" fn() = core::mem::transmute(a);
                f();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use core::ffi::c_void;

    unsafe extern "C" fn cmp_i32(a: *const c_void, b: *const c_void) -> i32 {
        // SAFETY: the test's i32 table.
        unsafe { (*(a as *const i32)).cmp(&*(b as *const i32)) as i32 }
    }

    #[test]
    fn bsearch_probes_like_wine() {
        let t: Vec<i32> = (0..100).map(|i| i * 2).collect();
        for k in -1..201 {
            // SAFETY: a sorted i32 table.
            let r = unsafe {
                super::bsearch(
                    (&k as *const i32).cast(),
                    t.as_ptr().cast(),
                    t.len(),
                    4,
                    Some(cmp_i32),
                )
            }
            .unwrap();
            if k >= 0 && k % 2 == 0 && k < 200 {
                assert_eq!(r as *const i32, &t[(k / 2) as usize] as *const i32);
            } else {
                assert!(r.is_null());
            }
        }
        let k = 0i32;
        // SAFETY: an empty table, then the declined cases.
        unsafe {
            let r = super::bsearch(
                (&k as *const i32).cast(),
                t.as_ptr().cast(),
                0,
                4,
                Some(cmp_i32),
            );
            assert_eq!(r, Some(core::ptr::null_mut()));
            assert_eq!(
                super::bsearch(
                    (&k as *const i32).cast(),
                    t.as_ptr().cast(),
                    3,
                    0,
                    Some(cmp_i32)
                ),
                None
            );
            assert_eq!(
                super::bsearch((&k as *const i32).cast(), t.as_ptr().cast(), 3, 4, None),
                None
            );
        }
    }
}
