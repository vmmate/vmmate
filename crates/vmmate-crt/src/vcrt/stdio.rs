// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! The printf string formatters of the pre-UCRT faces: msvcr100..120's
//! `_vsnprintf` family, the `_l` and `_s` forms, the same entry points as vmmate-msvcrt's in its
//! dialect ([`Dialect::legacy`]) and with its float state (the thread locale's decimal point and
//! `_get_output_format`, both the face's Wine copy's). Every entry declines while [`super::on`] is
//! off.

use crate::fmt::{self, Dialect, FloatInfo, Unit};
use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};

/// One face's printf state: its Wine copy's exports, resolved on first use (0: not yet, 1:
/// absent; only a lookup outside another one is cached, as `Module::wine_fn`).
pub struct Stdio {
    m: &'static vmmate_modrt::Module,
    dialect: Dialect,
    localeconv: AtomicUsize,
    output_format: AtomicUsize,
}

impl Stdio {
    /// The state of the face `name` (`msvcr100`, `msvcr110`, `msvcr120`) of module `m`.
    pub const fn new(m: &'static vmmate_modrt::Module, name: &str) -> Self {
        Self {
            m,
            dialect: Dialect::legacy(super::Ver::of(name)),
            localeconv: AtomicUsize::new(0),
            output_format: AtomicUsize::new(0),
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

    /// `!(_get_output_format() & _TWO_DIGIT_EXPONENT)`.
    fn three_digit_exp(&self) -> Option<bool> {
        let of = self.proc(&self.output_format, "_get_output_format")?;
        // SAFETY: the CRTs' `unsigned int _get_output_format(void)`.
        let of = unsafe {
            let of: unsafe extern "C" fn() -> u32 = core::mem::transmute(of);
            of()
        };
        Some(of & 1 == 0)
    }

    /// `localeconv()->decimal_point[0]` (ASCII only) and `_get_output_format()`.
    fn float_info(&self) -> Option<FloatInfo> {
        let lc = self.proc(&self.localeconv, "localeconv")?;
        // SAFETY: the CRTs' `struct lconv *localeconv(void)` (decimal_point is the first field).
        let dp = unsafe {
            let lc: unsafe extern "C" fn() -> *const *const u8 = core::mem::transmute(lc);
            let l = lc();
            if l.is_null() || (*l).is_null() {
                return None;
            }
            **l
        };
        if dp == 0 || dp >= 0x80 {
            return None;
        }
        Some(FloatInfo {
            decimal_point: dp,
            three_digit_exp: self.three_digit_exp()?,
        })
    }

    /// The float state of an `_l` call: the thread's for NULL, else the locale object's decimal
    /// point (msvcrt.dll's `threadlocinfo` layout, which every `_MSVCR_VER < 140` shares).
    ///
    /// # Safety
    /// `l` is NULL or a live `_locale_t` of this face's Wine copy.
    unsafe fn float_info_l(&self, l: *mut c_void) -> Option<FloatInfo> {
        if l.is_null() {
            return self.float_info();
        }
        // SAFETY: the caller's locale object.
        let dp = unsafe { crate::crt2::object_decimal_point(l, false)? };
        (dp < 0x80).then_some(FloatInfo {
            decimal_point: dp,
            three_digit_exp: self.three_digit_exp()?,
        })
    }

    /// `_vsnprintf` / `_vsnwprintf` (and `vsprintf`, `_vswprintf` with `INT_MAX`, `_vscprintf`,
    /// `_vscwprintf` with a NULL buffer): -1 when the output does not fit.
    ///
    /// # Safety
    /// The export's C contract.
    pub unsafe fn vsnprintf<C: Unit>(
        &self,
        s: *mut C,
        n: usize,
        f: *const C,
        ap: *const c_void,
    ) -> Option<i32> {
        if !super::on() {
            return None;
        }
        // SAFETY: the export's contract.
        unsafe { fmt::legacy_vsnprintf(s, n, f, ap, self.dialect, &|| self.float_info()) }
    }

    /// `_vsnprintf_l` / `_vsnwprintf_l` (and `_vscprintf_l`, `_vscwprintf_l`).
    ///
    /// # Safety
    /// The export's C contract; `l` NULL or a locale object of this face's Wine copy.
    pub unsafe fn vsnprintf_l<C: Unit>(
        &self,
        s: *mut C,
        n: usize,
        f: *const C,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        if !super::on() {
            return None;
        }
        // SAFETY: the export's contract and the caller's locale.
        let fl: fmt::FloatSrc<'_> = &|| unsafe { self.float_info_l(l) };
        // SAFETY: the export's contract.
        unsafe { fmt::legacy_vsnprintf(s, n, f, ap, self.dialect, fl) }
    }

    /// `_vsnprintf_s` / `_vsnwprintf_s` and their `_l` forms (Wine's `vsnprintf_s_l_opt`), and
    /// `vsprintf_s` (Wine: `vsnprintf`, the -1 of an overflow with no handler).
    ///
    /// # Safety
    /// The export's C contract.
    #[allow(clippy::too_many_arguments, reason = "the export's six arguments")]
    pub unsafe fn vsnprintf_s<C: Unit>(
        &self,
        s: *mut C,
        size: usize,
        count: usize,
        f: *const C,
        l: *mut c_void,
        ap: *const c_void,
    ) -> Option<i32> {
        if !super::on() {
            return None;
        }
        let report = |e: i32| crate::imp::invalid_parameter(self.m, e);
        // SAFETY: the caller's locale.
        let fl: fmt::FloatSrc<'_> = &|| unsafe { self.float_info_l(l) };
        // SAFETY: the export's contract.
        unsafe { fmt::vsnprintf_s(s, size, count, f, ap, self.dialect, &report, fl) }
    }
}
