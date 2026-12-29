// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! The CRT's second phase (docs/designs/crt-complete.md), behind `VMMATE_CRT2=1`
//! (default off: every export here declines to Wine's copy until the switch is on, read once at
//! process attach): number parsing (`num`), qsort and bsearch_s (`sort`), with the process
//! state they need read from the face's Wine copy (`errno`, the thread locale's decimal point
//! and LC_CTYPE, a `_locale_t`'s `threadlocinfo`), and gmtime/mkgmtime/strftime (`time`, "C" LC_TIME).
//!
//! The parameter checks Wine answers with the invalid-parameter handler (a NULL string, an
//! invalid base, a NULL comparator) are declined, so Wine's copy reports them.

use crate::num::{self, NumUnit};
use crate::time::{self, Tm};
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static ON: AtomicBool = AtomicBool::new(false);

/// `VMMATE_CRT2=1` was set when the process loaded this DLL.
#[inline]
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// For tests and the host: set the switch.
pub fn set_on(v: bool) {
    ON.store(v, Ordering::Relaxed);
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
    fn SetLastError(e: u32);
}

/// The DLL's attach hook (`vmmate_modrt::exports!`'s `attach`): reads `VMMATE_CRT2` on process
/// attach, keeping the loading thread's last error.
///
/// # Safety
/// DllMain's arguments.
pub unsafe fn attach(_h: *mut c_void, reason: u32, _r: *mut c_void) -> i32 {
    if reason == 1 {
        #[cfg(windows)]
        // SAFETY: this thread's TEB field.
        let e = unsafe { GetLastError() };
        set_on(std::env::var("VMMATE_CRT2").is_ok_and(|v| v == "1"));
        #[cfg(windows)]
        // SAFETY: as above.
        unsafe {
            SetLastError(e)
        };
    }
    1
}

/// The first character of a `_locale_t`'s decimal point (`locinfo->lconv->decimal_point`),
/// as printf and strtod read it; None for a NUL.
///
/// # Safety
/// `l` is a live `_locale_t` of the face's Wine copy (`ucrt`: ucrtbase.dll's layout).
pub unsafe fn object_decimal_point(l: *mut c_void, ucrt: bool) -> Option<u8> {
    // SAFETY: the caller's locale object: locinfo, then its lconv.
    unsafe {
        let info = *(l as *const *const u8);
        if info.is_null() {
            return None;
        }
        let lconv =
            core::ptr::read_unaligned(info.add(lconv_offset(ucrt)).cast::<*const *const u8>());
        if lconv.is_null() || (*lconv).is_null() {
            return None;
        }
        let dp = **lconv;
        (dp != 0).then_some(dp)
    }
}

/// One face's view of its Wine copy: the exports it reads, resolved on first use.
pub struct Face {
    pub m: &'static vmmate_modrt::Module,
    /// the DLL's `_MSVCR_VER` (msvcr100..120 too)
    pub ver: crate::vcrt::Ver,
    /// ucrtbase.dll (`_MSVCR_VER` 140), else msvcrt.dll (0) or msvcr1x0: `ver.ucrt()`
    pub ucrt: bool,
    lc_handle: usize,
    errno: AtomicUsize,
    localeconv: AtomicUsize,
    probe: crate::imp::LocaleProbe,
}

/// Where Wine's `threadlocinfo` keeps `lconv` (include/msvcrt/corecrt.h): after `lc_handle[6]`
/// (4 bytes each), `lc_id[6]` (6 bytes each), `lc_category[6]` (4 pointers each), `lc_clike`,
/// msvcrt's `mb_cur_max` and three refcount pointers, each pointer aligned. 64-bit: ucrtbase 312,
/// msvcrt.dll 296; i386: 192 and 188 (both checked under Wine 9 by crtoracle's `lconv` command).
const fn lconv_offset(ucrt: bool) -> usize {
    let p = size_of::<usize>();
    let after_ids = (crate::imp::lc_handle_offset(ucrt) + 24 + 36).div_ceil(p) * p;
    let after_clike = after_ids + 6 * 4 * p + 4 + if ucrt { 0 } else { 4 };
    after_clike.div_ceil(p) * p + 3 * p
}

impl Face {
    pub const fn new(m: &'static vmmate_modrt::Module, name: &str) -> Self {
        let ver = crate::vcrt::Ver::of(name);
        let ucrt = ver.ucrt();
        let lc_handle = crate::imp::lc_handle_offset(ucrt);
        Self {
            m,
            ver,
            ucrt,
            lc_handle,
            errno: AtomicUsize::new(0),
            localeconv: AtomicUsize::new(0),
            probe: crate::imp::LocaleProbe::new(),
        }
    }

    fn proc(&self, cache: &AtomicUsize, name: &str) -> Option<usize> {
        match cache.load(Ordering::Acquire) {
            0 => {
                let a = self.m.wine_proc(name);
                if !vmmate_modrt::resolving() {
                    cache.store(a.unwrap_or(1), Ordering::Release);
                }
                a
            }
            1 => None,
            a => Some(a),
        }
    }

    /// `*_errno() = e` in the face's Wine copy.
    pub fn set_errno(&self, e: i32) {
        if let Some(a) = self.proc(&self.errno, "_errno") {
            // SAFETY: the CRTs' `int *_errno(void)`.
            unsafe {
                let f: unsafe extern "C" fn() -> *mut i32 = core::mem::transmute(a);
                *f() = e;
            }
        }
    }

    /// The decimal point (ASCII only) of `l` or (NULL) the thread's locale.
    ///
    /// # Safety
    /// `l` is NULL or a live `_locale_t` of this face's Wine copy.
    pub unsafe fn decimal_point(&self, l: *mut c_void) -> Option<u8> {
        let dp = if l.is_null() {
            let lc = self.proc(&self.localeconv, "localeconv")?;
            // SAFETY: `struct lconv *localeconv(void)`; decimal_point is its first field.
            unsafe {
                let lc: unsafe extern "C" fn() -> *const *const u8 = core::mem::transmute(lc);
                let p = lc();
                if p.is_null() || (*p).is_null() {
                    return None;
                }
                **p
            }
        } else {
            // SAFETY: the caller's locale object.
            unsafe { object_decimal_point(l, self.ucrt)? }
        };
        (dp != 0 && dp < 0x80).then_some(dp)
    }

    /// Whether LC_CTYPE of `l` or (NULL) the thread's locale is "C" (false when unknown: the
    /// parsers then decline what depends on it).
    ///
    /// # Safety
    /// As [`Face::decimal_point`].
    pub unsafe fn c_ctype(&self, l: *mut c_void) -> bool {
        let fold = if l.is_null() {
            self.probe.thread_fold(self.m)
        } else {
            // SAFETY: as above.
            unsafe { crate::imp::locale_fold(l, self.lc_handle) }
        };
        fold == Some(crate::str::WFold::Ascii)
    }

    /// Whether LC_TIME of `l` or (NULL) the thread's locale is "C" (false when unknown).
    ///
    /// # Safety
    /// As [`Face::decimal_point`].
    pub unsafe fn c_time(&self, l: *mut c_void) -> bool {
        let c = if l.is_null() {
            self.probe.thread_c(self.m, crate::imp::LC_TIME)
        } else {
            // SAFETY: as above.
            unsafe { crate::imp::locale_c(l, self.lc_handle, crate::imp::LC_TIME) }
        };
        c == Some(true)
    }
}

/// `strtod` / `_strtod_l` / `atof` / `_atof_l` and the wide forms (`end` may be NULL).
/// msvcrt.dll's narrow parser clears errno first (`strtod_helper`, `_MSVCR_VER` 0).
///
/// # Safety
/// The export's C contract.
pub unsafe fn strtod<C: NumUnit>(
    f: &Face,
    s: *const C,
    end: *mut *mut C,
    l: *mut c_void,
) -> Option<f64> {
    if !on() || s.is_null() {
        return None;
    }
    // SAFETY: the caller's string and locale.
    let p = unsafe {
        let dp = f.decimal_point(l)?;
        num::strtod(s, dp, f.ucrt, || f.c_ctype(l))?
    };
    if !end.is_null() {
        // SAFETY: the caller's end pointer; p.end is inside the string.
        unsafe { *end = s.add(p.end) as *mut C };
    }
    if p.err != 0 {
        f.set_errno(p.err);
    } else if f.ver.strtod_clears_errno() && !C::WIDE {
        f.set_errno(0);
    }
    Some(p.value)
}

/// ucrtbase `strtof` / `_strtof_l` / `wcstof` / `_wcstof_l`.
///
/// # Safety
/// The export's C contract.
pub unsafe fn strtof<C: NumUnit>(
    f: &Face,
    s: *const C,
    end: *mut *mut C,
    l: *mut c_void,
) -> Option<f32> {
    if !on() || s.is_null() {
        return None;
    }
    // SAFETY: the caller's string and locale.
    let p = unsafe {
        let dp = f.decimal_point(l)?;
        num::strtof_with(s, dp, f.ucrt, || f.c_ctype(l))?
    };
    if !end.is_null() {
        // SAFETY: as strtod.
        unsafe { *end = s.add(p.end) as *mut C };
    }
    if p.err != 0 {
        f.set_errno(p.err);
    }
    Some(p.value)
}

/// What an integer export does after Wine's 64-bit parser.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Int {
    /// `_strtoi64` and the `ll` forms
    I64,
    /// `_strtoui64`
    U64,
    /// `strtol`, `_atol_l`, `_wtol`: LONG range, ERANGE
    Long,
    /// `strtoul`: ULONG_MAX above, 1 below -ULONG_MAX, ERANGE
    ULong,
    /// `_atoi_l`, ucrtbase `atoi`, `_wtoi`: INT range, ERANGE
    Int,
    /// msvcrt.dll's own `atoi` / `atol`: wrapping, no errno
    MsvcrtAtoi,
    /// `_wtoi64` / `_wtoi64_l`: wrapping 64-bit, no errno
    Wtoi64,
}

/// The integer family (`end` may be NULL; the `ato*` forms pass base 10 and NULL). The result's
/// bits: the export truncates to its own type.
///
/// # Safety
/// The export's C contract.
pub unsafe fn strtoi<C: NumUnit>(
    f: &Face,
    s: *const C,
    end: *mut *mut C,
    base: i32,
    l: *mut c_void,
    kind: Int,
) -> Option<u64> {
    if !on() || s.is_null() || base < 0 || base == 1 || base > 36 {
        return None;
    }
    // SAFETY: the caller's locale (asked only for a unit outside ASCII or an uppercase I).
    let cc = || unsafe { f.c_ctype(l) };
    if kind == Int::MsvcrtAtoi || kind == Int::Wtoi64 {
        // SAFETY: the caller's string.
        return unsafe { num::atoi_wrapping(s, cc, kind == Int::Wtoi64) };
    }
    // SAFETY: the caller's string.
    let p = unsafe { num::strtoi(s, base as u32, kind != Int::U64, cc)? };
    let (value, err) = match kind {
        Int::Long | Int::ULong => {
            let c = num::clamp_long(p, kind == Int::ULong);
            (u64::from(c.value), c.err)
        }
        Int::Int => {
            let v = p.value as i64;
            if v > i64::from(i32::MAX) {
                (i32::MAX as u32 as u64, num::ERANGE)
            } else if v < i64::from(i32::MIN) {
                (i32::MIN as u32 as u64, num::ERANGE)
            } else {
                (u64::from(v as i32 as u32), p.err)
            }
        }
        _ => (p.value, p.err),
    };
    if !end.is_null() {
        // SAFETY: as strtod.
        unsafe { *end = s.add(p.end) as *mut C };
    }
    if err != 0 {
        f.set_errno(err);
    }
    Some(value)
}

pub type Cmp = unsafe extern "C" fn(*const c_void, *const c_void) -> i32;
pub type CmpS = unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void) -> i32;

/// `qsort` / `qsort_s` (Wine's `qsort_s` checks; a failed one is declined, an overflowing
/// `nmemb * size` returns as Wine's does, untouched).
///
/// # Safety
/// The export's C contract.
pub unsafe fn qsort_s(
    base: *mut c_void,
    n: usize,
    size: usize,
    cmp: Option<CmpS>,
    ctx: *mut c_void,
) -> Option<()> {
    let cmp = cmp?;
    if !on() || (base.is_null() && n != 0) || size == 0 {
        return None;
    }
    if n.checked_mul(size).is_none() || n < 2 {
        return Some(());
    }
    // SAFETY: the caller's table of n elements and its comparator.
    unsafe { crate::sort::sort(base.cast(), n, size, |a, b| cmp(ctx, a.cast(), b.cast())) };
    Some(())
}

/// `qsort`.
///
/// # Safety
/// The export's C contract.
pub unsafe fn qsort(base: *mut c_void, n: usize, size: usize, cmp: Option<Cmp>) -> Option<()> {
    let cmp = cmp?;
    if !on() || (base.is_null() && n != 0) || size == 0 {
        return None;
    }
    if n.checked_mul(size).is_none() || n < 2 {
        return Some(());
    }
    // SAFETY: the caller's table of n elements and its comparator.
    unsafe { crate::sort::sort(base.cast(), n, size, |a, b| cmp(a.cast(), b.cast())) };
    Some(())
}

/// `bsearch_s`: Wine's checks (a zero size, a NULL comparator: declined) and probe order.
///
/// # Safety
/// The export's C contract.
pub unsafe fn bsearch_s(
    key: *const c_void,
    base: *const c_void,
    n: usize,
    size: usize,
    cmp: Option<CmpS>,
    ctx: *mut c_void,
) -> Option<*mut c_void> {
    let cmp = cmp?;
    if !on() || size == 0 {
        return None;
    }
    let (mut min, mut max) = (0isize, n as isize - 1);
    while min <= max {
        let cur = min + (max - min) / 2;
        let p = (base as *const u8).wrapping_add(cur as usize * size);
        // SAFETY: an element of the caller's table, handed to its comparator.
        let r = unsafe { cmp(ctx, key, p.cast()) };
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

/// `strftime` / `_strftime_l` (`C` = `u8`) and `wcsftime` / `_wcsftime_l` (`u16`) in the "C"
/// LC_TIME of `l` or the thread's locale; any other LC_TIME, a NULL `tm` and every
/// [`time::strftime`] decline go to Wine.
///
/// # Safety
/// The export's C contract.
pub unsafe fn strftime<C: crate::fmt::Unit>(
    f: &Face,
    out: *mut C,
    max: usize,
    fmt: *const C,
    tm: *const Tm,
    l: *mut c_void,
) -> Option<usize> {
    // SAFETY: the caller's locale.
    if !on() || tm.is_null() || !unsafe { f.c_time(l) } {
        return None;
    }
    // SAFETY: the caller's tm, buffer and format.
    let r = unsafe { time::strftime_v(out, max, fmt, &tm.read_unaligned(), f.ver)? };
    if r.errno != 0 {
        f.set_errno(r.errno);
    }
    Some(r.ret)
}

/// ucrtbase `__stdio_common_vsscanf` / `__stdio_common_vswscanf` ([`crate::scan::vsscanf`]: the
/// decimal point of `l` or the thread's locale, white space by the thread's LC_CTYPE).
///
/// # Safety
/// The export's C contract.
pub unsafe fn common_vsscanf<C: crate::fmt::Unit>(
    f: &Face,
    options: u64,
    input: *const C,
    len: usize,
    fmt: *const C,
    l: *mut c_void,
    ap: *const c_void,
) -> Option<i32> {
    if !on() {
        return None;
    }
    // SAFETY: the caller's locale, input, format and va_list.
    unsafe {
        let opts = crate::scan::ScanOpts::ucrtbase(
            options,
            f.decimal_point(l)?,
            f.c_ctype(core::ptr::null_mut()),
        );
        crate::scan::vsscanf(input, len, fmt, ap, opts)
    }
}

/// `_gmtime64_s`: a NULL pointer or a time outside the face's range goes to Wine.
///
/// # Safety
/// The export's C contract.
pub unsafe fn gmtime64_s(f: &Face, res: *mut Tm, secs: *const i64) -> Option<i32> {
    if !on() || res.is_null() || secs.is_null() {
        return None;
    }
    // SAFETY: the caller's pointers.
    unsafe {
        let tm = time::gmtime64_v(secs.read_unaligned(), f.ver)?;
        res.write_unaligned(tm);
    }
    Some(0)
}

/// `_gmtime32_s` (Wine widens the time and calls `_gmtime64_s`).
///
/// # Safety
/// The export's C contract.
pub unsafe fn gmtime32_s(f: &Face, res: *mut Tm, secs: *const i32) -> Option<i32> {
    if !on() || res.is_null() || secs.is_null() {
        return None;
    }
    // SAFETY: the caller's pointers.
    unsafe {
        let tm = time::gmtime64_v(secs.read_unaligned().into(), f.ver)?;
        res.write_unaligned(tm);
    }
    Some(0)
}

const EINVAL: i32 = 22;

/// `_mkgmtime64` (`_mkgmtime` on 64-bit msvcrt.dll): -1 is Wine's EINVAL.
///
/// # Safety
/// The export's C contract.
pub unsafe fn mkgmtime64(f: &Face, tm: *mut Tm) -> Option<i64> {
    if !on() || tm.is_null() {
        return None;
    }
    // SAFETY: the caller's tm.
    let mut t = unsafe { tm.read_unaligned() };
    let r = time::mkgmtime64(&mut t)?;
    // SAFETY: as above.
    unsafe { tm.write_unaligned(t) };
    if r == -1 {
        f.set_errno(EINVAL);
    }
    Some(r)
}

/// `_mkgmtime32`: `_mkgmtime64`, -1 when the result does not fit.
///
/// # Safety
/// The export's C contract.
pub unsafe fn mkgmtime32(f: &Face, tm: *mut Tm) -> Option<i32> {
    // SAFETY: the export's contract.
    let r = unsafe { mkgmtime64(f, tm)? };
    Some(i32::try_from(r).unwrap_or(-1))
}

#[cfg(test)]
mod layout_tests {
    #[test]
    fn threadlocinfo_offsets_per_pointer_width() {
        let (u, m) = (super::lconv_offset(true), super::lconv_offset(false));
        if size_of::<usize>() == 8 {
            assert_eq!((crate::imp::lc_handle_offset(true), u, m), (24, 312, 296));
        } else {
            assert_eq!((crate::imp::lc_handle_offset(true), u, m), (20, 192, 188));
        }
        assert_eq!(crate::imp::lc_handle_offset(false), 12);
        assert!(crate::imp::is_ucrt("ucrtbase") && !crate::imp::is_ucrt("msvcrt"));
    }
}
