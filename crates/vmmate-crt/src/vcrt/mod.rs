// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! The Visual C++ runtimes before the UCRT as faces of this crate (see
//! docs/designs/crt-complete.md §7): msvcr100.dll, msvcr110.dll, msvcr120.dll and vcruntime140.dll,
//! served by `crates/vmmate-msvcr1x0` behind `VMMATE_VCRT` (1 or 2; default off).
//!
//! Wine builds these DLLs from one C source (dlls/msvcrt), once per `_MSVCR_VER` (msvcrt.dll 0,
//! msvcr100 100, msvcr110 110, msvcr120 120, ucrtbase 140): two versions differ only where an
//! `#if _MSVCR_VER` says so. [`Ver`] is that number, and each of its predicates is one such branch
//! of a family this crate serves (the table in crt-complete.md §7.2, with the Wine source line of
//! each), so a face takes its behaviour from its module name alone.
//!
//! [`on`] is the faces' process switch, read once by [`attach`]: off, every export of these DLLs
//! (the lean ones included) declines to the Wine copy, so an environment that still has a set
//! installed behaves as Wine's builtin.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};

pub mod stdio;

/// A CRT DLL's `_MSVCR_VER`: 0 (msvcrt.dll), 100, 110, 120 (msvcr1x0.dll), 140 (ucrtbase.dll,
/// and vcruntime140.dll, which Wine builds as a part of the UCRT).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ver(pub u16);

const fn eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

impl Ver {
    pub const MSVCRT: Ver = Ver(0);
    pub const MSVCR100: Ver = Ver(100);
    pub const MSVCR110: Ver = Ver(110);
    pub const MSVCR120: Ver = Ver(120);
    pub const UCRT: Ver = Ver(140);

    /// The version of the module `name` (`msvcrt`, `msvcr100`, `msvcr110`, `msvcr120`,
    /// `ucrtbase`, `vcruntime140`); any other name is msvcrt.dll's.
    pub const fn of(name: &str) -> Ver {
        if eq(name, "ucrtbase") || eq(name, "vcruntime140") {
            Ver::UCRT
        } else if eq(name, "msvcr120") {
            Ver::MSVCR120
        } else if eq(name, "msvcr110") {
            Ver::MSVCR110
        } else if eq(name, "msvcr100") {
            Ver::MSVCR100
        } else {
            Ver::MSVCRT
        }
    }

    /// The two faces before this table: ucrtbase.dll (`true`) or msvcrt.dll.
    pub const fn of_ucrt(ucrt: bool) -> Ver {
        if ucrt { Ver::UCRT } else { Ver::MSVCRT }
    }

    /// The UCRT (`_MSVCR_VER >= 140`): its `threadlocinfo` layout, the strtod grammar with
    /// infinity, nan and hexadecimal, printf's options, strftime's C99 conversions.
    pub const fn ucrt(self) -> bool {
        self.0 >= 140
    }

    /// `strncmp` answers -1/0/1 (string.c: `_WIN64 || _UCRT || 70 || 71 || >= 110`); else the
    /// byte difference, which only i386 builds of msvcrt.dll and msvcr100 return.
    pub const fn strncmp_sign(self) -> bool {
        !cfg!(target_arch = "x86") || self.0 >= 110
    }

    /// msvcrt.dll's narrow `strtod` clears errno first (string.c `strtod_helper`, `== 0`).
    pub const fn strtod_clears_errno(self) -> bool {
        self.0 == 0
    }

    /// `atoi` / `atol` are msvcrt.dll's own wrapping loop (`== 0`); later versions call
    /// `_atoi_l` / `_atol_l` (clamped, ERANGE).
    pub const fn own_atoi(self) -> bool {
        self.0 == 0
    }

    /// printf's `z`, `t` and `j` size prefixes (printf.h: `== 0 || >= 140`): msvcr80..120 stop
    /// the size loop there.
    pub const fn printf_c99_sizes(self) -> bool {
        self.0 == 0 || self.0 >= 140
    }

    /// strftime goes through a wide temporary and wcsftime formats wide (time.c `> 90`); before,
    /// strftime formats narrow and wcsftime converts the narrow result.
    pub const fn strftime_wide(self) -> bool {
        self.0 > 90
    }

    /// The exports of the C99 math functions (`exp2`, `log2`, `cbrt`, `trunc`, `round` and their
    /// f32 forms; math.c `>= 120`).
    pub const fn c99_math(self) -> bool {
        self.0 >= 120
    }

    /// `_gmtime64_s`'s accepted times (time.c `MIN_GMTIME64_TIME` / `MAX_GMTIME64_TIME`, Wine
    /// 11; Wine 9 had msvcrt.dll's range in every DLL).
    pub const fn gmtime64_range(self) -> (i64, i64) {
        const MAX: i64 = crate::time::MAX_TIME64;
        if self.0 == 0 {
            (0, MAX)
        } else if self.0 >= 140 {
            (-43_200, MAX + 1_605_600)
        } else {
            (-43_200, MAX + 46_800)
        }
    }
}

static ON: AtomicBool = AtomicBool::new(false);

/// `VMMATE_VCRT` was 1 or 2 when the process loaded this DLL.
#[inline(always)]
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The gate of the faces' common exports ([`crate::crt_exports!`]'s `p1`): [`on`], or this thread
/// is resolving a Wine copy. Off, the lean exports decline to Wine's copy, but the face's own Rust
/// calls them too (the compiler's memcpy, memset, memcmp, strlen land on this DLL's exports), and
/// inside a lookup of Wine's copy that copy cannot take a nested call (vmmate-modrt's resolve
/// depth): a decline there aborts. Measured under Linux Wine 9 (2026-11-06): msvcr100's first
/// declined strncmp ended the process with c0000409 before this gate served those calls.
/// Switched off, a call pays one relaxed load ([`vmmate_modrt::any_resolving`]) before it declines;
/// the thread-local check runs only while some thread is inside a lookup.
#[inline(always)]
pub fn serves() -> bool {
    on() || (vmmate_modrt::any_resolving() && resolving())
}

/// [`vmmate_modrt::resolving`], keeping the thread's last error (i686's thread_local is
/// TlsGetValue, which sets it to 0), out of the hot path.
#[cold]
#[inline(never)]
fn resolving() -> bool {
    #[cfg(windows)]
    // SAFETY: this thread's TEB field.
    let e = unsafe { GetLastError() };
    let r = vmmate_modrt::resolving();
    #[cfg(windows)]
    // SAFETY: as above.
    unsafe {
        SetLastError(e)
    };
    r
}

/// For tests and the host: set the switch (and the CRT2 switch, which these DLLs follow).
pub fn set_on(v: bool) {
    ON.store(v, Ordering::Relaxed);
    crate::crt2::set_on(v);
}

/// Whether a `VMMATE_VCRT` value turns the faces on.
pub fn switch_value(v: Option<&str>) -> bool {
    matches!(v, Some("1" | "2"))
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
    fn SetLastError(e: u32);
}

/// The faces' attach hook (`vmmate_modrt::exports!`'s `attach`): reads `VMMATE_VCRT` on process
/// attach, which also turns on the second-phase families in this DLL (its own `crt2` switch), keeping
/// the loading thread's last error.
///
/// # Safety
/// DllMain's arguments.
pub unsafe fn attach(_h: *mut c_void, reason: u32, _r: *mut c_void) -> i32 {
    if reason == 1 {
        #[cfg(windows)]
        // SAFETY: this thread's TEB field.
        let e = unsafe { GetLastError() };
        set_on(switch_value(std::env::var("VMMATE_VCRT").ok().as_deref()));
        #[cfg(windows)]
        // SAFETY: as above.
        unsafe {
            SetLastError(e)
        };
    }
    1
}

#[cfg(test)]
mod tests;
