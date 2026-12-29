// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-modrt/LICENSE)
//! vmmate's module runtime: what a partial Rust replacement of a Windows DLL shares (see
//! docs/designs/wine-exit.md §5 and §9).
//!
//! A replaced module `<m>.dll` is three files per environment, made by `scripts/build-module.py`
//! from the crate's exports and Wine's export table:
//! - the front `<m>.dll` (ARM64X in system32: an aarch64 view and an ARM64EC view; i386 in
//!   syswow64): forwarders only. Each export the crate implements forwards to the face's Rust
//!   build (`vmmate_<m>_arm64.dll`, `vmmate_<m>_ec.dll`, `vmmate_<m>_x86.dll`); every other export
//!   forwards to Wine's own copy, installed beside it as `<m>_wine.dll`;
//! - the Rust builds, whose exports are made by [`exports!`]: each checks its route
//!   ([`Route`]), runs the Rust implementation, and goes to Wine's export when the
//!   implementation declines (returns `None`) or a kill switch names it.
//!
//! Switches (read once per process, from the environment):
//! | variable | effect |
//! |---|---|
//! | `VMMATE_<M>_WINE=a,b` | those exports go to Wine's copy (`*` or `all`: every export) |
//! | `VMMATE_<M>_VERIFY=1` | exports with a verify hook run both and count differences |
//! | `VMMATE_MODSTATS=<dir>` | at process exit, `<dir>\<m>-<face>-<pid>.modstats`: per export `rust fallback vdiff` |
//!
//! `<M>` is the module name upper-cased (`VERSION`). Counters are per export, relaxed atomics
//! (a few ns; no lock). Kill switches and decline are the module-level twin of vmmate-nt's
//! per-system-call fallback (own-runtime.md): the same `rust` / `fallback` / `vdiff` columns.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub mod comreg;
pub mod crt;

/// Exports a kill list never sends to Wine: their Rust implementation already runs Wine's export
/// and only adds a fix-up (`DllRegisterServer`: Wine's registration, then [`comreg`]'s; under a
/// kill switch Wine's registration alone would leave COM on Wine's copy for good).
pub const NEVER_KILLED: &[&str] = &["DllRegisterServer"];

/// The face this build serves (the stats header and file name).
pub const FACE: &str = if cfg!(target_arch = "arm64ec") {
    "arm64ec"
} else if cfg!(target_arch = "aarch64") {
    "aarch64"
} else if cfg!(target_arch = "x86") {
    "i386"
} else if cfg!(target_arch = "x86_64") {
    "x86_64"
} else {
    "host"
};

/// Where one call goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// The Rust implementation (it may still decline to Wine).
    Rust,
    /// Wine's export, without running Rust (kill switch).
    Wine,
    /// Both, through the export's verify hook (verify mode).
    Verify,
}

/// One export's counters and its resolved Wine entry.
pub struct Export {
    pub name: &'static str,
    rust: AtomicU64,
    fallback: AtomicU64,
    vdiff: AtomicU64,
    /// Wine's entry: 0 unresolved, 1 absent, else the address.
    wine: AtomicUsize,
}

impl Export {
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            rust: AtomicU64::new(0),
            fallback: AtomicU64::new(0),
            vdiff: AtomicU64::new(0),
            wine: AtomicUsize::new(0),
        }
    }

    /// `(rust, fallback, vdiff)` so far.
    pub fn counts(&self) -> (u64, u64, u64) {
        (
            self.rust.load(Ordering::Relaxed),
            self.fallback.load(Ordering::Relaxed),
            self.vdiff.load(Ordering::Relaxed),
        )
    }
}

/// Per-process switches of one module.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Config {
    /// Per export: go to Wine (kill switch).
    pub wine: Vec<bool>,
    pub verify: bool,
    pub stats_dir: Option<String>,
    /// `VMMATE_<M>_SERVE`: a module-defined narrowing of what Rust serves (bcrypt: `aes,hash`); unset or
    /// empty is no narrowing (everything the module serves, as `VMMATE_CRYPTO=1`).
    pub serve: Option<String>,
}

impl Config {
    /// The switches from a variable lookup (`get("VERSION_WINE")` etc., the `VMMATE_` prefix
    /// added by the caller); unknown export names in a kill list are ignored.
    pub fn parse(module: &str, exports: &[Export], get: impl Fn(&str) -> Option<String>) -> Self {
        let up = module.to_ascii_uppercase();
        let mut wine = vec![false; exports.len()];
        if let Some(list) = get(&format!("{up}_WINE")) {
            for item in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if item == "*" || item.eq_ignore_ascii_case("all") {
                    wine.iter_mut().for_each(|w| *w = true);
                } else if let Some(i) = exports.iter().position(|e| e.name == item) {
                    wine[i] = true;
                }
            }
            for (w, e) in wine.iter_mut().zip(exports) {
                *w &= !NEVER_KILLED.contains(&e.name);
            }
        }
        let verify = get(&format!("{up}_VERIFY")).is_some_and(|v| v == "1");
        let stats_dir = get("MODSTATS").filter(|d| !d.is_empty());
        let serve = get(&format!("{up}_SERVE"))
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty());
        Self {
            wine,
            verify,
            stats_dir,
            serve,
        }
    }
}

thread_local! {
    /// How deep this thread is in [`Module::wine_proc`] (0: not resolving).
    static RESOLVE_DEPTH: core::cell::Cell<u8> = const { core::cell::Cell::new(0) };
}

/// This thread is inside a [`Module::wine_proc`] (a Wine copy may be loading): what a lookup
/// finds now must not be cached (see [`Module::wine_fn`]).
#[must_use]
pub fn resolving() -> bool {
    RESOLVE_DEPTH.with(core::cell::Cell::get) != 0
}

/// Lookups in [`Module::wine_proc`] now, on any thread of the process.
static RESOLVERS: AtomicUsize = AtomicUsize::new(0);

/// Some thread may be inside a [`Module::wine_proc`]: one relaxed load, for a hot path that would
/// otherwise ask [`resolving`] (thread-local storage, which on i686 resets the last error) on
/// every call. False means this thread is not resolving (a thread's own increment precedes, in
/// program order, every call it makes inside the lookup); true means ask [`resolving`].
#[inline(always)]
#[must_use]
pub fn any_resolving() -> bool {
    RESOLVERS.load(Ordering::Relaxed) != 0
}

/// One replaced module: its exports (in [`exports!`] order) and Wine's copy.
pub struct Module {
    pub name: &'static str,
    /// Wine's copy, NUL-terminated UTF-16 (`version_wine.dll`).
    pub wine_dll: &'static [u16],
    pub exports: &'static [Export],
    cfg: OnceLock<Config>,
    #[cfg_attr(not(windows), allow(dead_code, reason = "host builds resolve nothing"))]
    wine_module: AtomicUsize,
}

impl Module {
    #[must_use]
    pub const fn new(
        name: &'static str,
        wine_dll: &'static [u16],
        exports: &'static [Export],
    ) -> Self {
        Self {
            name,
            wine_dll,
            exports,
            cfg: OnceLock::new(),
            wine_module: AtomicUsize::new(0),
        }
    }

    pub fn config(&self) -> &Config {
        self.cfg.get_or_init(|| {
            // the first call reads the environment: the caller's last error stays its own (Wine's
            // export would not touch it; the snmpapi probe saw it reset)
            sys::keep_last_error(|| {
                Config::parse(self.name, self.exports, |v| {
                    std::env::var(format!("VMMATE_{v}")).ok()
                })
            })
        })
    }

    #[inline]
    pub fn route(&self, i: usize) -> Route {
        let c = self.config();
        if c.wine[i] {
            Route::Wine
        } else if c.verify {
            Route::Verify
        } else {
            Route::Rust
        }
    }

    /// Whether the kill switch sends the export `name` to Wine (false for an unknown name).
    pub fn killed(&self, name: &str) -> bool {
        self.exports
            .iter()
            .position(|e| e.name == name)
            .is_some_and(|i| self.config().wine[i])
    }

    #[inline]
    pub fn served(&self, i: usize) {
        self.exports[i].rust.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn fell_back(&self, i: usize) {
        self.exports[i].fallback.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn differed(&self, i: usize) {
        self.exports[i].vdiff.fetch_add(1, Ordering::Relaxed);
    }

    /// Wine's export `i` (from `<m>_wine.dll`, loaded on first need), or None when that DLL or
    /// export is absent (then the Rust implementation must serve the call).
    pub fn wine_fn(&self, i: usize) -> Option<usize> {
        let e = &self.exports[i];
        match e.wine.load(Ordering::Acquire) {
            0 => {}
            1 => return None,
            a => return Some(a),
        }
        // Loading Wine's copy must not change the caller's last error, nor may the thread-local
        // depth check (i686-pc-windows-gnu's thread_local! is TlsGetValue, which sets it to 0).
        sys::keep_last_error(|| {
            let a = self.wine_proc(e.name);
            // Cached only from a lookup that could load (and so holds a reference): a nested one
            // found the copy mid-load without a reference, and if that load then fails the copy
            // is unmapped (the address would dangle); its "absent" may also change once the load
            // ends.
            if !resolving() {
                e.wine.store(a.unwrap_or(1), Ordering::Release);
            }
            a
        })
    }

    /// Any export of Wine's copy (uncached: [`Module::wine_fn`] caches the module's own; a face
    /// caches what else it needs, e.g. ucrtbase's `_errno`).
    ///
    /// Loading Wine's copy runs Wine code that may call this module's own exports (Wine's DLLs
    /// import msvcrt/ucrtbase `memcpy`: kill-switched lean exports came back here
    /// until the stack overflowed). So a lookup made while this thread already resolves does not
    /// load: it finds the copy only when it is already mapped (the load in progress maps it
    /// before running its imports and initialisers), and a lookup inside that lookup gets None
    /// (the caller's Rust serves it, or a decline with nothing to take it aborts).
    pub fn wine_proc(&self, export: &str) -> Option<usize> {
        let depth = RESOLVE_DEPTH.with(core::cell::Cell::get);
        if depth >= 2 {
            return None;
        }
        RESOLVERS.fetch_add(1, Ordering::Relaxed);
        RESOLVE_DEPTH.with(|d| d.set(depth + 1));
        let a = sys::resolve(self, export, depth == 0);
        RESOLVE_DEPTH.with(|d| d.set(depth));
        RESOLVERS.fetch_sub(1, Ordering::Relaxed);
        a
    }

    /// `DllRegisterServer` of this front: Wine's copy's registration, then its classes pointed
    /// back at the front ([`comreg::register_server`]). Returns Wine's HRESULT.
    #[cfg(windows)]
    pub fn register_server(&self) -> i32 {
        let wine = self.wine_proc("DllRegisterServer");
        // SAFETY: Wine's export of that name (no arguments, an HRESULT)
        unsafe { comreg::register_server(self.name, wine) }
    }

    /// The counters as text: a header, then `export rust fallback vdiff` for every export used.
    pub fn stats_text(&self, pid: u32) -> String {
        let mut s = format!(
            "# vmmate-modstats module {} face {FACE} pid {pid}\n",
            self.name
        );
        for e in self.exports {
            let (r, f, d) = e.counts();
            if r + f + d > 0 {
                s.push_str(&format!("{} {r} {f} {d}\n", e.name));
            }
        }
        s
    }

    /// Writes the counters when `VMMATE_MODSTATS` names a directory (DllMain's process detach).
    pub fn write_stats(&self) {
        let Some(dir) = self.cfg.get().and_then(|c| c.stats_dir.as_deref()) else {
            return;
        };
        let pid = std::process::id();
        let path = format!("{dir}\\{}-{FACE}-{pid}.modstats", self.name);
        // best effort: a missing or read-only directory loses only the report
        let _ = std::fs::write(path, self.stats_text(pid));
    }

    /// DllMain's work: the switches read on process attach (so [`Module::lean_wine`] sees
    /// them from the first call on), the counters on process detach.
    pub fn dll_main(&self, reason: u32) {
        match reason {
            1 => {
                self.config();
            }
            0 => self.write_stats(),
            _ => {}
        }
    }

    /// The route of a lean export (`#[lean]` in [`exports!`]): only the kill switch, read
    /// without initialising the switches (a lean export such as `memcpy` is what the switches'
    /// own initialisation calls: before DllMain's attach has read them, every call is Rust's).
    #[inline(always)]
    pub fn lean_wine(&self, i: usize) -> bool {
        self.cfg.get().is_some_and(|c| c.wine[i])
    }
}

/// A verify hook's outcome (verify mode runs Rust and Wine on the same call).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verified<R> {
    /// Both ran and agreed: the caller gets Rust's answer (counted `rust`).
    Same(R),
    /// Rust declined: the caller gets Wine's answer (counted `fallback`).
    Declined(R),
    /// Both ran and differed: the caller gets Wine's value and Wine's out-data, the oracle
    /// (counted `fallback` and `vdiff`).
    Differed(R),
}

/// One call of an export made by [`exports!`]: the route, the counters, Wine's export on a kill
/// switch or decline. `F` is the export's function pointer type.
///
/// # Safety
/// `F` is the signature of Wine's export `i`; `rust`, `wine` and `verify` call with the caller's
/// arguments under the export's contract.
#[inline(always)]
pub unsafe fn dispatch<F: Copy, R>(
    m: &Module,
    i: usize,
    rust: impl FnOnce() -> Option<R>,
    wine: impl FnOnce(F) -> R,
    verify: Option<impl FnOnce(F) -> Verified<R>>,
) -> R {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    let route = m.route(i);
    let w = || {
        m.wine_fn(i).map(|a| {
            // SAFETY: an export address of Wine's copy, with this signature by contract.
            unsafe { core::mem::transmute_copy::<usize, F>(&a) }
        })
    };
    if route == Route::Wine
        && let Some(f) = w()
    {
        m.fell_back(i);
        return wine(f);
    }
    if route == Route::Verify
        && let Some(v) = verify
        && let Some(f) = w()
    {
        return match v(f) {
            Verified::Same(r) => {
                m.served(i);
                r
            }
            Verified::Declined(r) => {
                m.fell_back(i);
                r
            }
            Verified::Differed(r) => {
                m.fell_back(i);
                m.differed(i);
                r
            }
        };
    }
    match rust() {
        Some(r) => {
            m.served(i);
            r
        }
        None => match w() {
            Some(f) => {
                m.fell_back(i);
                wine(f)
            }
            // a decline with no Wine copy to take the call: nothing correct is left to do
            None => std::process::abort(),
        },
    }
}

/// One call of a lean export (`#[lean]` in [`exports!`]): the hot, stateless functions the
/// compiler itself emits calls to (`memcpy`, `memset`, `strlen`, ...). No served counter (one
/// shared cache line per call would cost more than a short copy) and no verify mode; the kill
/// switch and a decline go to Wine as for [`dispatch`], and a fallback is counted.
///
/// # Safety
/// As [`dispatch`].
#[inline(always)]
pub unsafe fn dispatch_lean<F: Copy, R>(
    m: &Module,
    i: usize,
    rust: impl Fn() -> Option<R>,
    wine: impl FnOnce(F) -> R,
) -> R {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // `rust` called at one place only, so it inlines into the export (WX-2f: a second call
    // site kept memset's body out of line, a call and two frames per memset); a kill switch
    // with no Wine copy to take the call runs Rust, all there is
    if (!m.lean_wine(i) || m.wine_fn(i).is_none())
        && let Some(r) = rust()
    {
        return r;
    }
    // SAFETY: as this function.
    unsafe { lean_fallback(m, i, wine) }
}

/// [`dispatch_lean`]'s Wine side, out of the hot path: Wine's export, or abort when Rust
/// declined and there is no Wine copy.
///
/// # Safety
/// As [`dispatch`].
#[cold]
#[inline(never)]
unsafe fn lean_fallback<F: Copy, R>(m: &Module, i: usize, wine: impl FnOnce(F) -> R) -> R {
    match m.wine_fn(i) {
        Some(a) => {
            m.fell_back(i);
            // SAFETY: an export address of Wine's copy, with this signature by contract.
            wine(unsafe { core::mem::transmute_copy::<usize, F>(&a) })
        }
        None => std::process::abort(),
    }
}

/// `"name"` as a NUL-terminated UTF-16 array (const; ASCII only).
#[macro_export]
macro_rules! wide {
    ($s:expr) => {{
        const S: &str = $s;
        const N: usize = S.len() + 1;
        const W: [u16; N] = {
            let b = S.as_bytes();
            let mut w = [0u16; N];
            let mut i = 0;
            while i < b.len() {
                assert!(b[i] < 0x80, "ASCII only");
                w[i] = b[i] as u16;
                i += 1;
            }
            w
        };
        &W
    }};
}

/// Declares the module and its implemented exports:
///
/// ```ignore
/// vmmate_modrt::exports! {
///     module VERSION = "version";
///     fn VerQueryValueW(block: *const c_void, sub: *const u16, out: *mut *mut c_void, len: *mut u32) -> i32
///         => imp::ver_query_value_w, verify imp::verify_ver_query_value_w;
///     fn GetFileVersionInfoSizeW(name: *const u16, handle: *mut u32) -> u32 => imp::size_w;
/// }
/// ```
/// For each: an exported `extern "system"` function that follows [`Module::route`]. The
/// implementation is `unsafe fn(args) -> Option<R>` (None: decline, the call goes to Wine);
/// the optional verify hook is `unsafe fn(wine: unsafe extern "system" fn(args) -> R, args) ->
/// Verified<R>`: it runs both (Rust on private buffers where the export writes) and returns
/// [`Verified::Same`] with Rust's result, [`Verified::Declined`] with Wine's when Rust declined,
/// or [`Verified::Differed`] with Wine's value after leaving Wine's out-data in the caller's
/// buffers (Wine stays the oracle). `module M = "m", abi "C";` makes every export (and the verify
/// hook's Wine pointer) cdecl instead of `"system"`: the C runtime's convention, which differs from
/// stdcall on i386 only (a stdcall CRT export pops its arguments, then the cdecl
/// caller pops them again). Also defines `DllMain` (counters at exit); `module M = "m",
/// attach path;` also calls `unsafe fn(hinst, reason, reserved) -> i32` from it (the module's own
/// DllMain work, e.g. a translated Wine DllMain), whose result DllMain returns.
/// An export marked `#[not_i386]` is left out of an i386 build (Wine's `-arch=!i386`: the export
/// does not exist there, so a decline would have no Wine copy to reach); it may have a verify hook.
/// Another tag, or `#[lean]` with a verify hook, is a compile error naming the export.
/// An export marked `#[lean]` (no verify hook) is a C-runtime hot path, see [`dispatch_lean`]:
/// its implementation must not reach itself through a compiler-emitted libcall.
#[macro_export]
macro_rules! exports {
    (
        module $m:ident = $name:literal $(, attach $att:path)?;
        $($items:tt)*
    ) => {
        $crate::exports! { module $m = $name $(, attach $att)?, abi "system"; $($items)* }
    };
    (
        module $m:ident = $name:literal $(, attach $att:path)?, abi $abi:literal;
        $( $(#[$lean:ident])? fn $f:ident ( $($a:ident : $t:ty),* $(,)? ) -> $r:ty => $imp:path $(, verify $vf:path)? ; )*
    ) => {
        #[allow(non_camel_case_types, dead_code, reason = "one variant per export name: its index")]
        #[repr(usize)]
        enum __VmmIdx { $($f),* }
        const __VMM_N: usize = [$(stringify!($f)),*].len();
        static __VMM_EXPORTS: [$crate::Export; __VMM_N] = [$($crate::Export::new(stringify!($f))),*];
        pub static $m: $crate::Module =
            $crate::Module::new($name, $crate::wide!(concat!($name, "_wine.dll")), &__VMM_EXPORTS);

        $( $crate::exports!(@one $m $abi; [$($lean)?] [$($vf)?] $f ($($a: $t),*) -> $r => $imp); )*

        #[cfg(windows)]
        #[unsafe(no_mangle)]
        #[allow(non_snake_case, reason = "the Windows entry point's name")]
        extern "system" fn DllMain(_h: *mut ::core::ffi::c_void, reason: u32, _r: *mut ::core::ffi::c_void) -> i32 {
            $m.dll_main(reason);
            // the module's own DllMain work (a translated Wine DllMain):
            // `unsafe fn(hinst, reason, reserved) -> i32`, its result is DllMain's
            let ret = 1;
            $(
                // SAFETY: the loader's DllMain arguments, passed on unchanged.
                let ret = unsafe { $att(_h, reason, _r) };
            )?
            ret
        }
    };
    (@one $m:ident $abi:literal; [lean] [] $f:ident ($($a:ident: $t:ty),*) -> $r:ty => $imp:path) => {
        #[unsafe(no_mangle)]
        #[doc = concat!("`", stringify!($f), "` (lean): Rust, or Wine's copy on decline or kill switch.")]
        /// # Safety
        /// The Windows contract of this export.
        pub unsafe extern "C" fn $f($($a: $t),*) -> $r {
            // SAFETY: the caller's arguments, passed on unchanged.
            unsafe {
                $crate::dispatch_lean::<unsafe extern "C" fn($($t),*) -> $r, $r>(
                    &$m,
                    __VmmIdx::$f as usize,
                    move || $imp($($a),*),
                    move |w| w($($a),*),
                )
            }
        }
    };
    (@one $m:ident $abi:literal; [not_i386] [] $f:ident ($($a:ident: $t:ty),*) -> $r:ty => $imp:path) => {
        #[cfg(not(target_arch = "x86"))]
        $crate::exports!(@one $m $abi; [] [] $f ($($a: $t),*) -> $r => $imp);
    };
    (@one $m:ident $abi:literal; [not_i386] [$vf:path] $f:ident ($($a:ident: $t:ty),*) -> $r:ty => $imp:path) => {
        #[cfg(not(target_arch = "x86"))]
        $crate::exports!(@one $m $abi; [] [$vf] $f ($($a: $t),*) -> $r => $imp);
    };
    (@one $m:ident $abi:literal; [lean] [$vf:path] $f:ident ($($a:ident: $t:ty),*) -> $r:ty => $imp:path) => {
        ::core::compile_error!(concat!("exports!: `", stringify!($f), "` is #[lean], which takes no verify hook"));
    };
    (@one $m:ident $abi:literal; [] [] $f:ident ($($a:ident: $t:ty),*) -> $r:ty => $imp:path) => {
        $crate::exports!(@fn $m $abi; $f ($($a: $t),*) -> $r => $imp;
            ::core::option::Option::None::<fn(unsafe extern $abi fn($($t),*) -> $r) -> $crate::Verified<$r>>);
    };
    (@one $m:ident $abi:literal; [] [$vf:path] $f:ident ($($a:ident: $t:ty),*) -> $r:ty => $imp:path) => {
        $crate::exports!(@fn $m $abi; $f ($($a: $t),*) -> $r => $imp;
            ::core::option::Option::Some(move |w: unsafe extern $abi fn($($t),*) -> $r| {
                // SAFETY: the caller's arguments; the hook keeps the export's contract.
                unsafe { $vf(w, $($a),*) }
            }));
    };
    (@one $m:ident $abi:literal; [$tag:ident] [$($vf:path)?] $f:ident ($($a:ident: $t:ty),*) -> $r:ty => $imp:path) => {
        ::core::compile_error!(concat!("exports!: unknown tag #[", stringify!($tag), "] on `", stringify!($f),
            "`: #[lean] or #[not_i386]"));
    };
    (@fn $m:ident $abi:literal; $f:ident ($($a:ident: $t:ty),*) -> $r:ty => $imp:path; $verify:expr) => {
        #[unsafe(no_mangle)]
        #[doc = concat!("`", stringify!($f), "`: Rust, or Wine's copy on decline or kill switch.")]
        /// # Safety
        /// The Windows contract of this export.
        pub unsafe extern $abi fn $f($($a: $t),*) -> $r {
            // SAFETY: the caller's arguments, passed to the implementation, the verify hook or
            // Wine's export of the same name and signature unchanged.
            unsafe {
                $crate::dispatch::<unsafe extern $abi fn($($t),*) -> $r, $r>(
                    &$m,
                    __VmmIdx::$f as usize,
                    move || $imp($($a),*),
                    move |w| w($($a),*),
                    $verify,
                )
            }
        }
    };
}

/// std's prebuilt i686 objects keep calls to the DWARF unwinder's `_Unwind_Resume` in landing
/// pads that panic=abort never reaches, and the Mac's i686 MinGW toolchain's libgcc_eh is the SJLJ
/// one (no such symbol): every module built on this crate gets this one (never called). A DWARF
/// libgcc_eh (Ubuntu's) has the real one, so build.rs sets `vmmate_sjlj_eh` only for an SJLJ one; test
/// harnesses unwind and take the real one too (engine/README.md).
#[cfg(all(windows, target_arch = "x86", panic = "abort", vmmate_sjlj_eh))]
#[unsafe(no_mangle)]
extern "C" fn _Unwind_Resume() -> ! {
    std::process::abort()
}

#[cfg(windows)]
mod sys {
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
        fn GetLastError() -> u32;
        fn SetLastError(e: u32);
    }

    /// Runs `f` and restores the thread's last error (runtime work a Windows export must not
    /// show its caller).
    pub(crate) fn keep_last_error<T>(f: impl FnOnce() -> T) -> T {
        // SAFETY: reads this thread's TEB field.
        let e = unsafe { GetLastError() };
        let r = f();
        // SAFETY: writes this thread's TEB field.
        unsafe { SetLastError(e) };
        r
    }

    /// `load` false: only a copy already mapped (no loader work beyond the lookup; the handle
    /// is not kept, as no reference is taken).
    pub fn resolve(m: &super::Module, export: &str, load: bool) -> Option<usize> {
        use std::sync::atomic::Ordering;
        #[cfg(test)]
        if let Some(h) = HOOK.with(core::cell::Cell::get) {
            return h(m, export, load);
        }
        let mut h = m.wine_module.load(Ordering::Acquire);
        if h == 0 && load {
            // SAFETY: a NUL-terminated wide name; the module stays loaded for the process.
            h = unsafe { LoadLibraryW(m.wine_dll.as_ptr()) } as usize;
            if h == 0 {
                return None;
            }
            m.wine_module.store(h, Ordering::Release);
        } else if h == 0 {
            // SAFETY: a NUL-terminated wide name.
            h = unsafe { GetModuleHandleW(m.wine_dll.as_ptr()) } as usize;
            if h == 0 {
                return None;
            }
        }
        // on the stack: no allocation, so a kill-switched lean export (`memcpy`) resolves
        // without calling itself
        let mut name = [0u8; 128];
        if export.len() >= name.len() {
            return None;
        }
        for (d, s) in name.iter_mut().zip(export.bytes()) {
            *d = s;
        }
        // SAFETY: a loaded module and a NUL-terminated name.
        let p = unsafe { GetProcAddress(h as *mut c_void, name.as_ptr()) } as usize;
        (p > 1).then_some(p)
    }

    #[cfg(test)]
    pub use super::test_loader::HOOK;
}

#[cfg(not(windows))]
mod sys {
    /// Host builds have no last error.
    pub(crate) fn keep_last_error<T>(f: impl FnOnce() -> T) -> T {
        f()
    }

    /// Host builds (tests) have no Wine copy.
    pub fn resolve(m: &super::Module, export: &str, load: bool) -> Option<usize> {
        #[cfg(test)]
        if let Some(h) = HOOK.with(core::cell::Cell::get) {
            return h(m, export, load);
        }
        let _ = (m, export, load);
        None
    }

    #[cfg(test)]
    pub use super::test_loader::HOOK;
}

/// A test's stand-in for the Windows loader, on every target (the Windows faces' tests run
/// under Wine too, where the real loader would find no `*_wine.dll` copies).
#[cfg(test)]
mod test_loader {
    type Hook = fn(&super::Module, &str, bool) -> Option<usize>;

    thread_local! {
        pub static HOOK: core::cell::Cell<Option<Hook>> = const { core::cell::Cell::new(None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static EX: [Export; 3] = [Export::new("A"), Export::new("B"), Export::new("C")];

    fn get(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn kill_switches() {
        let c = Config::parse("version", &EX, get(&[("VERSION_WINE", "B, nope ,")]));
        assert_eq!(c.wine, [false, true, false]);
        assert!(!c.verify);
        let c = Config::parse(
            "version",
            &EX,
            get(&[("VERSION_WINE", "*"), ("VERSION_VERIFY", "1")]),
        );
        assert_eq!(c.wine, [true, true, true]);
        assert!(c.verify);
        let c = Config::parse(
            "version",
            &EX,
            get(&[("VERSION_WINE", "all"), ("MODSTATS", "C:\\s")]),
        );
        assert_eq!(c.wine, [true, true, true]);
        assert_eq!(c.stats_dir.as_deref(), Some("C:\\s"));
        assert_eq!(Config::parse("version", &EX, get(&[])).wine, [false; 3]);
        // the serve narrowing: trimmed, lower case, empty is none
        let serve = |p| Config::parse("bcrypt", &EX, get(p)).serve;
        assert_eq!(serve(&[("BCRYPT_SERVE", " AES ")]), Some("aes".into()));
        assert_eq!(serve(&[("BCRYPT_SERVE", "")]), None);
        assert_eq!(Config::parse("bcrypt", &EX, get(&[])).serve, None);
    }

    #[test]
    fn killed_by_name() {
        static KX: [Export; 2] = [
            Export::new("DllRegisterServer"),
            Export::new("DllGetClassObject"),
        ];
        static M: Module = Module::new("comregkilltest", wide!("comregkilltest_wine.dll"), &KX);
        // SAFETY: a variable no other test reads, set before this module's switches are read
        unsafe { std::env::set_var("VMMATE_COMREGKILLTEST_WINE", "*") };
        assert!(M.killed("DllGetClassObject"));
        assert!(!M.killed("DllRegisterServer"), "never killed");
        assert!(!M.killed("Nope"));
    }

    #[test]
    fn registration_is_never_killed() {
        static REG: [Export; 2] = [
            Export::new("DllRegisterServer"),
            Export::new("DllGetClassObject"),
        ];
        for list in ["*", "DllRegisterServer,DllGetClassObject"] {
            let c = Config::parse("dsound", &REG, |k| {
                (k == "DSOUND_WINE").then(|| list.to_string())
            });
            assert_eq!(c.wine, [false, true], "{list}");
        }
    }

    #[test]
    fn wide_names() {
        let w: &[u16] = wide!("ab_wine.dll");
        assert_eq!(w.len(), 12);
        assert_eq!(w[0], u16::from(b'a'));
        assert_eq!(w[11], 0);
    }

    mod demo {
        crate::exports! {
            module DEMO = "demo";
            fn Twice(x: u32) -> u32 => twice;
            fn Half(x: u32) -> u32 => half;
        }
        unsafe fn twice(x: u32) -> Option<u32> {
            Some(x * 2)
        }
        unsafe fn half(x: u32) -> Option<u32> {
            x.is_multiple_of(2).then_some(x / 2)
        }
    }

    /// Review finding (WX-2d LOW): a decline made while this thread loads Wine's copy found
    /// nothing and aborted. Now the nested lookup finds the copy already mapped (no load), and
    /// only a lookup nested in that one gets None.
    #[test]
    fn reentrant_resolve() {
        use std::cell::RefCell;
        thread_local!(static CALLS: RefCell<Vec<(String, bool)>> = const { RefCell::new(vec![]) });
        fn hook(m: &Module, export: &str, load: bool) -> Option<usize> {
            CALLS.with(|c| c.borrow_mut().push((export.to_string(), load)));
            if load {
                // Wine's copy loading: its code calls back into this module, twice nested
                assert_eq!(m.wine_proc("inner"), Some(0x2000));
                return Some(0x1000);
            }
            assert_eq!(m.wine_proc("innermost"), None);
            Some(0x2000)
        }
        sys::HOOK.with(|h| h.set(Some(hook)));
        assert_eq!(demo::DEMO.wine_fn(1), Some(0x1000));
        // cached: no second lookup
        assert_eq!(demo::DEMO.wine_fn(1), Some(0x1000));
        sys::HOOK.with(|h| h.set(None));
        let calls = CALLS.with(|c| c.borrow().clone());
        assert_eq!(
            calls,
            [("Half".to_string(), true), ("inner".to_string(), false)]
        );
        assert_eq!(RESOLVE_DEPTH.with(core::cell::Cell::get), 0);
        // a nested miss is not cached as absent (the outer load may still succeed)
        static EX2: [Export; 1] = [Export::new("X")];
        static M2: Module = Module::new("m2", wide!("m2_wine.dll"), &EX2);
        fn miss(m: &Module, _e: &str, load: bool) -> Option<usize> {
            if load {
                assert_eq!(m.wine_fn(0), None);
                assert_eq!(m.exports[0].wine.load(Ordering::Relaxed), 0);
                return Some(0x3000);
            }
            None
        }
        sys::HOOK.with(|h| h.set(Some(miss)));
        assert_eq!(M2.wine_fn(0), Some(0x3000));
        sys::HOOK.with(|h| h.set(None));
        // review WX-2d: a nested HIT (the copy mid-load, no reference) is not cached either: the
        // outer load fails here, so that address would dangle
        static EX3: [Export; 1] = [Export::new("Y")];
        static M3: Module = Module::new("m3", wide!("m3_wine.dll"), &EX3);
        fn fails(m: &Module, _e: &str, load: bool) -> Option<usize> {
            if load {
                assert!(resolving());
                assert_eq!(m.wine_fn(0), Some(0x4000));
                assert_eq!(m.exports[0].wine.load(Ordering::Relaxed), 0);
                return None; // the load failed: the copy is unmapped again
            }
            Some(0x4000)
        }
        sys::HOOK.with(|h| h.set(Some(fails)));
        assert_eq!(M3.wine_fn(0), None);
        sys::HOOK.with(|h| h.set(None));
        assert_eq!(
            M3.exports[0].wine.load(Ordering::Relaxed),
            1,
            "absent, not 0x4000"
        );
        assert!(!resolving());
    }

    #[test]
    fn verify_outcomes_are_counted() {
        static VX: [Export; 1] = [Export::new("V")];
        static VM: Module = Module::new("verifydemo", wide!("verifydemo_wine.dll"), &VX);
        extern "system" fn wine_twice(x: u32) -> u32 {
            x * 2
        }
        VM.cfg
            .set(Config {
                wine: vec![false],
                verify: true,
                stats_dir: None,
                serve: None,
            })
            .unwrap();
        VX[0]
            .wine
            .store(wine_twice as *const () as usize, Ordering::Release);
        assert_eq!(VM.route(0), Route::Verify);
        type F = extern "system" fn(u32) -> u32;
        let call = |v: fn(F) -> Verified<u32>| {
            // SAFETY: `F` is the stored function's signature.
            unsafe { dispatch::<F, u32>(&VM, 0, || Some(0), |w| w(1), Some(v)) }
        };
        assert_eq!(call(|w| Verified::Same(w(3))), 6);
        assert_eq!(VX[0].counts(), (1, 0, 0));
        assert_eq!(call(|w| Verified::Declined(w(4))), 8);
        assert_eq!(VX[0].counts(), (1, 1, 0));
        assert_eq!(call(|w| Verified::Differed(w(5))), 10);
        assert_eq!(VX[0].counts(), (1, 2, 1));
    }

    #[test]
    fn served_and_counted() {
        // SAFETY: plain value functions.
        unsafe {
            assert_eq!(demo::Twice(21), 42);
            assert_eq!(demo::Half(8), 4);
        }
        let s = demo::DEMO.stats_text(7);
        assert!(s.starts_with("# vmmate-modstats module demo face "), "{s}");
        assert!(
            s.contains("Twice 1 0 0\n") && s.contains("Half 1 0 0\n"),
            "{s}"
        );
        assert_eq!(demo::DEMO.route(0), Route::Rust);
    }
}
