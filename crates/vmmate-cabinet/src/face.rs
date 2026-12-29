// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/cabinet/fdi.c
//   Copyright 2000-2002 Stuart Caie
//   Copyright 2002 Patrik Stridvall
//   Copyright 2003 Greg Turner
//! The cabinet.dll face: FDICreate, FDIIsCabinet, FDICopy, FDIDestroy and FDITruncateCabinet in
//! Rust ([crate::fdi]); FCI*, Extract, DeleteExtractedFiles, DllGetVersion and the compression API
//! go to Wine's copy (cabinet_wine.dll) through the generated front.
//!
//! Switches: VMMATE_CABINET=0 turns the face off (on by default since the all-on build; off,
//! FDICreate declines, so every handle is Wine's and every other export declines on it).
//! VMMATE_CABINET_WINE=<exports> as for every
//! module; FDICreate declines while any FDI export is killed, so one handle never meets both
//! implementations. VMMATE_CABINET_THREADS=<n> sets the decode workers (0: decode on the caller's
//! thread). Every export is cdecl (DIAMONDAPI), so each is a lean export (extern "C").

use crate::fdi::{self, CabinetInfo, Config, CopyResult, Host, Notification};
use core::ffi::{c_char, c_void};
use std::sync::OnceLock;

pub type PfnAlloc = unsafe extern "C" fn(u32) -> *mut c_void;
pub type PfnFree = unsafe extern "C" fn(*mut c_void);
pub type PfnOpen = unsafe extern "C" fn(*mut c_char, i32, i32) -> isize;
pub type PfnRead = unsafe extern "C" fn(isize, *mut c_void, u32) -> u32;
pub type PfnClose = unsafe extern "C" fn(isize) -> i32;
pub type PfnSeek = unsafe extern "C" fn(isize, i32, i32) -> i32;
pub type PfnNotify = unsafe extern "C" fn(i32, *mut Notification) -> isize;

/// ERF.
#[repr(C)]
pub struct Erf {
    pub oper: i32,
    pub kind: i32,
    pub error: i32,
}

vmmate_modrt::exports! {
    module CABINET = "cabinet";
    #[lean] fn FDICreate(alloc: Option<PfnAlloc>, free: Option<PfnFree>, open: Option<PfnOpen>, read: Option<PfnRead>, write: Option<PfnRead>, close: Option<PfnClose>, seek: Option<PfnSeek>, cpu: i32, perf: *mut Erf) -> *mut c_void
        => imp::create;
    #[lean] fn FDIIsCabinet(hfdi: *mut c_void, hf: isize, info: *mut CabinetInfo) -> i32
        => imp::is_cabinet;
    #[lean] fn FDICopy(hfdi: *mut c_void, cabinet: *mut c_char, path: *mut c_char, flags: i32, notify: Option<PfnNotify>, decrypt: *mut c_void, pv: *mut c_void) -> i32
        => imp::copy;
    #[lean] fn FDIDestroy(hfdi: *mut c_void) -> i32
        => imp::destroy;
    #[lean] fn FDITruncateCabinet(hfdi: *mut c_void, name: *mut c_char, folder: u16) -> i32
        => imp::truncate;
}

/// Our HFDI's first word. Wine's FDI_Int starts with its own magic (0xfdfdfd05), so a handle of
/// either kind is told apart by its first u32, as Wine's get_fdi_ptr reads it.
const MAGIC: u32 = 0x766d_6366;
const FDI_EXPORTS: [&str; 5] = [
    "FDICreate",
    "FDIIsCabinet",
    "FDICopy",
    "FDIDestroy",
    "FDITruncateCabinet",
];

/// Our FDI context, allocated through the app's allocator as Wine's is. The block may be
/// misaligned (an app's allocator owes us no alignment), so it is only ever read and written with
/// unaligned copies, never borrowed.
#[repr(C)]
#[derive(Clone, Copy)]
struct Fdi {
    magic: u32,
    alloc: PfnAlloc,
    free: PfnFree,
    open: PfnOpen,
    read: PfnRead,
    write: PfnRead,
    close: PfnClose,
    seek: PfnSeek,
    cpu: i32,
    perf: *mut Erf,
    /// Wine's context for the same callbacks, made at the first cabinet-set FDICopy.
    wine: *mut c_void,
}

/// The environment read keeps the caller's last error (a missing variable sets one).
fn env(name: &str) -> Option<String> {
    let last = sys::get_last_error();
    let v = std::env::var(name).ok();
    sys::set_last_error(last);
    v
}

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch_on(env("VMMATE_CABINET").as_deref()))
}

/// `VMMATE_CABINET`'s value: on unless exactly `0` (on by default since the all-on build,
/// docs/release/all-on-switches.md).
pub(crate) fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// VMMATE_CABINET_STATS=1: one line of process totals on stderr after every FDICopy.
fn stats() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env("VMMATE_CABINET_STATS").as_deref() == Some("1"))
}

fn config() -> Config {
    static CFG: OnceLock<Config> = OnceLock::new();
    *CFG.get_or_init(|| {
        let mut c = Config::for_host();
        if let Some(n) = env("VMMATE_CABINET_THREADS").and_then(|v| v.parse::<usize>().ok()) {
            c.threads = n.min(16);
        }
        c
    })
}

/// The app's callbacks behind [Host], on the caller's thread. last tracks the thread's last error
/// as Wine's FDICopy would have it: what the app's latest callback left, or what set_error set. It
/// is set before every callback and on return, so our own runtime's calls (thread creation,
/// timed waits) never show, and Wine's SetLastError sites keep their order against the callbacks.
struct AppHost {
    fdi: Fdi,
    notify: PfnNotify,
    last: u32,
}

impl AppHost {
    fn f(&self) -> &Fdi {
        &self.fdi
    }

    /// The thread's last error as Wine's code would have it when the callback starts (our runtime
    /// may have changed it since), then what the callback leaves.
    fn before(&self) {
        sys::set_last_error(self.last);
    }

    fn after(&mut self) {
        self.last = sys::get_last_error();
    }
}

impl Host for AppHost {
    fn alloc(&mut self, cb: u32) -> *mut c_void {
        self.before();
        // SAFETY: the app's allocator.
        let p = unsafe { (self.f().alloc)(cb) };
        self.after();
        p
    }
    fn free(&mut self, p: *mut c_void) {
        self.before();
        // SAFETY: a block from the app's allocator.
        unsafe { (self.f().free)(p) };
        self.after();
    }
    fn open(&mut self, name: &mut [u8], oflag: i32, pmode: i32) -> isize {
        self.before();
        // SAFETY: a NUL-terminated name the callback may read.
        let r = unsafe { (self.f().open)(name.as_mut_ptr().cast(), oflag, pmode) };
        self.after();
        r
    }
    fn read(&mut self, hf: isize, buf: &mut [u8]) -> u32 {
        self.before();
        let n = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: buf holds n bytes.
        let r = unsafe { (self.f().read)(hf, buf.as_mut_ptr().cast(), n) };
        self.after();
        r
    }
    fn write(&mut self, hf: isize, buf: &[u8]) -> u32 {
        self.before();
        let n = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: buf holds n bytes; PFNWRITE takes a non-const pointer it does not write through.
        let r = unsafe { (self.f().write)(hf, buf.as_ptr().cast_mut().cast(), n) };
        self.after();
        r
    }
    fn close(&mut self, hf: isize) -> i32 {
        self.before();
        // SAFETY: the app's close callback.
        let r = unsafe { (self.f().close)(hf) };
        self.after();
        r
    }
    fn seek(&mut self, hf: isize, dist: i32, kind: i32) -> i32 {
        self.before();
        // SAFETY: the app's seek callback.
        let r = unsafe { (self.f().seek)(hf, dist, kind) };
        self.after();
        r
    }
    fn notify(&mut self, kind: i32, n: &mut Notification) -> isize {
        self.before();
        // SAFETY: the app's notification callback, with a notification alive for the call.
        let r = unsafe { (self.notify)(kind, n) };
        self.after();
        r
    }
    fn set_error(&mut self, oper: i32, err: u32) {
        let perf = self.f().perf;
        if !perf.is_null() {
            // SAFETY: the ERF the app gave FDICreate (Wine writes it unchecked).
            unsafe {
                (*perf).oper = oper;
                (*perf).kind = err as i32;
                (*perf).error = 1;
            }
        }
        if err != 0 {
            self.last = err;
        }
    }
    fn set_last_error(&mut self, err: u32) {
        self.last = err;
    }
}

/// hfdi as our context, or None for anything else (Wine's handle, NULL, garbage), which goes to
/// Wine's export and gets Wine's answer.
///
/// # Safety
/// hfdi is NULL or points at readable memory, as Wine's get_fdi_ptr assumes.
unsafe fn ours(hfdi: *mut c_void) -> Option<*mut Fdi> {
    if hfdi.is_null() {
        return None;
    }
    // SAFETY: the function's contract; Wine reads the same first word.
    let magic = unsafe { hfdi.cast::<u32>().read_unaligned() };
    (magic == MAGIC).then_some(hfdi.cast())
}

fn wine_export(name: &str) -> Option<usize> {
    CABINET.wine_proc(name)
}

/// strlen-bounded bytes of a C string, or None for NULL.
///
/// # Safety
/// s is NULL or NUL-terminated.
unsafe fn cbytes<'a>(s: *const c_char) -> Option<&'a [u8]> {
    if s.is_null() {
        return None;
    }
    // SAFETY: the function's contract.
    Some(unsafe { core::ffi::CStr::from_ptr(s) }.to_bytes())
}

mod imp {
    use super::*;

    #[allow(clippy::too_many_arguments, reason = "FDICreate's signature")]
    pub unsafe fn create(
        alloc: Option<PfnAlloc>,
        free: Option<PfnFree>,
        open: Option<PfnOpen>,
        read: Option<PfnRead>,
        write: Option<PfnRead>,
        close: Option<PfnClose>,
        seek: Option<PfnSeek>,
        cpu: i32,
        perf: *mut Erf,
    ) -> Option<*mut c_void> {
        if !enabled() || FDI_EXPORTS.iter().any(|e| CABINET.killed(e)) {
            return None;
        }
        // Wine's NULL checks and its unchecked uses of the others stay Wine's
        let (Some(alloc), Some(free), Some(open), Some(read), Some(write), Some(close), Some(seek)) =
            (alloc, free, open, read, write, close, seek)
        else {
            return None;
        };
        if perf.is_null() {
            return None;
        }
        // SAFETY: the app's allocator.
        let p = unsafe { alloc(core::mem::size_of::<Fdi>() as u32) }.cast::<Fdi>();
        if p.is_null() {
            // SAFETY: the app's ERF.
            unsafe {
                (*perf).oper = fdi::FDIERROR_ALLOC_FAIL;
                (*perf).kind = 0;
                (*perf).error = 1;
            }
            return Some(core::ptr::null_mut());
        }
        // SAFETY: a fresh block of size_of::<Fdi>() bytes; the app's allocator aligns as malloc.
        unsafe {
            p.write_unaligned(Fdi {
                magic: MAGIC,
                alloc,
                free,
                open,
                read,
                write,
                close,
                seek,
                cpu,
                perf,
                wine: core::ptr::null_mut(),
            })
        };
        Some(p.cast())
    }

    pub unsafe fn is_cabinet(hfdi: *mut c_void, hf: isize, info: *mut CabinetInfo) -> Option<i32> {
        // SAFETY: the export's contract.
        let f = unsafe { ours(hfdi) }?;
        if info.is_null() {
            sys::set_last_error(fdi::ERROR_BAD_ARGUMENTS);
            return Some(0);
        }
        let mut h = AppHost {
            // SAFETY: a context made by create, checked by ours(), alive for the call.
            fdi: unsafe { f.read_unaligned() },
            notify: no_notify,
            last: sys::get_last_error(),
        };
        let mut out = CabinetInfo::default();
        let ok = fdi::is_cabinet(&mut h, hf, &mut out);
        if ok {
            // SAFETY: the caller's FDICABINETINFO.
            unsafe { info.write_unaligned(out) };
        }
        sys::set_last_error(h.last);
        Some(i32::from(ok))
    }

    unsafe extern "C" fn no_notify(_kind: i32, _n: *mut Notification) -> isize {
        0
    }

    pub unsafe fn copy(
        hfdi: *mut c_void,
        cabinet: *mut c_char,
        path: *mut c_char,
        flags: i32,
        notify: Option<PfnNotify>,
        decrypt: *mut c_void,
        pv: *mut c_void,
    ) -> Option<i32> {
        // SAFETY: the export's contract.
        let f = unsafe { ours(hfdi) }?;
        let Some(notify) = notify else {
            // Wine calls it unchecked; failing beats sending our handle to Wine's export
            return Some(0);
        };
        let mut h = AppHost {
            // SAFETY: a context made by create, checked by ours(), alive for the call.
            fdi: unsafe { f.read_unaligned() },
            notify,
            last: sys::get_last_error(),
        };
        // SAFETY: NUL-terminated strings or NULL, as Wine's strlen assumes.
        let (c, p) = unsafe { (cbytes(cabinet), cbytes(path)) };
        let mut cfg = config();
        if sys::loader_lock_held() {
            // workers could not get past DLL_THREAD_ATTACH, and the scope would wait for them
            cfg.threads = 0;
        }
        let r = fdi::copy(&mut h, c, p, path.cast(), pv, cfg);
        if stats() {
            eprintln!("{}", fdi::stats_line());
        }
        match r {
            CopyResult::Done(ok) => {
                sys::set_last_error(h.last);
                Some(i32::from(ok))
            }
            CopyResult::Fallback => {
                sys::set_last_error(h.last);
                // SAFETY: f is our live context; the arguments are the caller's.
                unsafe { copy_wine(f, cabinet, path, flags, notify, decrypt, pv) }
            }
        }
    }

    /// A cabinet set: Wine's FDICopy on Wine's context for the same callbacks.
    ///
    /// # Safety
    /// f is our live context; the rest are FDICopy's arguments.
    unsafe fn copy_wine(
        f: *mut Fdi,
        cabinet: *mut c_char,
        path: *mut c_char,
        flags: i32,
        notify: PfnNotify,
        decrypt: *mut c_void,
        pv: *mut c_void,
    ) -> Option<i32> {
        type Create = unsafe extern "C" fn(
            PfnAlloc,
            PfnFree,
            PfnOpen,
            PfnRead,
            PfnRead,
            PfnClose,
            PfnSeek,
            i32,
            *mut Erf,
        ) -> *mut c_void;
        type Copy = unsafe extern "C" fn(
            *mut c_void,
            *mut c_char,
            *mut c_char,
            i32,
            PfnNotify,
            *mut c_void,
            *mut c_void,
        ) -> i32;
        // SAFETY: the function's contract.
        let mut fr = unsafe { f.read_unaligned() };
        let (Some(create), Some(copy)) = (wine_export("FDICreate"), wine_export("FDICopy")) else {
            // SAFETY: the app's ERF.
            unsafe {
                (*fr.perf).oper = fdi::FDIERROR_CORRUPT_CABINET;
                (*fr.perf).kind = 0;
                (*fr.perf).error = 1;
            }
            return Some(0);
        };
        if fr.wine.is_null() {
            // SAFETY: Wine's FDICreate, with this signature.
            let create: Create = unsafe { core::mem::transmute::<usize, Create>(create) };
            // SAFETY: the callbacks and ERF the app gave our FDICreate.
            fr.wine = unsafe {
                create(
                    fr.alloc, fr.free, fr.open, fr.read, fr.write, fr.close, fr.seek, fr.cpu,
                    fr.perf,
                )
            };
            if fr.wine.is_null() {
                return Some(0);
            }
            // SAFETY: our live context's field, written unaligned.
            unsafe { core::ptr::addr_of_mut!((*f).wine).write_unaligned(fr.wine) };
        }
        // SAFETY: Wine's FDICopy, with this signature.
        let copy: Copy = unsafe { core::mem::transmute::<usize, Copy>(copy) };
        // SAFETY: Wine's live context and the caller's arguments.
        Some(unsafe { copy(fr.wine, cabinet, path, flags, notify, decrypt, pv) })
    }

    pub unsafe fn destroy(hfdi: *mut c_void) -> Option<i32> {
        // SAFETY: the export's contract.
        let f = unsafe { ours(hfdi) }?;
        // SAFETY: our live context; it is not used after this.
        let fr = unsafe { f.read_unaligned() };
        if !fr.wine.is_null() {
            type Destroy = unsafe extern "C" fn(*mut c_void) -> i32;
            if let Some(d) = wine_export("FDIDestroy") {
                // SAFETY: Wine's FDIDestroy, with this signature, on Wine's live context.
                unsafe { core::mem::transmute::<usize, Destroy>(d)(fr.wine) };
            }
        }
        // SAFETY: our live context's first field, written unaligned before the block goes back.
        unsafe { core::ptr::addr_of_mut!((*f).magic).write_unaligned(0) };
        let free = fr.free;
        // SAFETY: the block our create took from the app's allocator.
        unsafe { free(hfdi) };
        Some(1)
    }

    pub unsafe fn truncate(hfdi: *mut c_void, _name: *mut c_char, _folder: u16) -> Option<i32> {
        // SAFETY: the export's contract.
        unsafe { ours(hfdi) }?;
        sys::set_last_error(fdi::ERROR_CALL_NOT_IMPLEMENTED);
        Some(0)
    }
}

#[cfg(windows)]
mod sys {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
        fn SetLastError(e: u32);
        fn GetCurrentThreadId() -> u32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetCurrentPeb() -> *const u8;
    }

    /// Whether this thread owns the loader lock (FDICopy from a DllMain): PEB.LoaderLock's
    /// OwningThread, a thread id, as Windows and Wine keep it.
    pub fn loader_lock_held() -> bool {
        // PEB.LoaderLock (x64 and ARM64 layout 0x110, i386 0xa0); RTL_CRITICAL_SECTION's
        // OwningThread follows DebugInfo, LockCount and RecursionCount
        const LOADER_LOCK: usize = if cfg!(target_pointer_width = "64") {
            0x110
        } else {
            0xa0
        };
        const OWNER: usize = core::mem::size_of::<usize>() + 8;
        // SAFETY: the current PEB lives as long as the process; LoaderLock is NULL or points at
        // the loader's critical section, read as plain words.
        unsafe {
            let peb = RtlGetCurrentPeb();
            if peb.is_null() {
                return false;
            }
            let cs = peb.add(LOADER_LOCK).cast::<*const u8>().read_unaligned();
            if cs.is_null() {
                return false;
            }
            let owner = cs.add(OWNER).cast::<usize>().read_unaligned();
            owner != 0 && owner == GetCurrentThreadId() as usize
        }
    }

    pub fn get_last_error() -> u32 {
        // SAFETY: no arguments.
        unsafe { GetLastError() }
    }

    pub fn set_last_error(e: u32) {
        // SAFETY: no pointers.
        unsafe { SetLastError(e) }
    }
}

#[cfg(not(windows))]
mod sys {
    pub fn loader_lock_held() -> bool {
        false
    }

    use std::cell::Cell;

    thread_local! {
        static LAST: Cell<u32> = const { Cell::new(0) };
    }

    pub fn get_last_error() -> u32 {
        LAST.with(Cell::get)
    }

    pub fn set_last_error(e: u32) {
        LAST.with(|l| l.set(e));
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn LdrLockLoaderLock(flags: u32, result: *mut u32, magic: *mut usize) -> i32;
        fn LdrUnlockLoaderLock(flags: u32, magic: usize) -> i32;
    }

    #[test]
    fn loader_lock_is_seen() {
        assert!(!super::sys::loader_lock_held());
        let mut magic = 0usize;
        // SAFETY: flags 0 (wait), no result pointer, a cookie for the unlock.
        let locked = unsafe { LdrLockLoaderLock(0, core::ptr::null_mut(), &mut magic) };
        assert_eq!(locked, 0);
        let held = super::sys::loader_lock_held();
        // SAFETY: the cookie LdrLockLoaderLock returned on this thread.
        let unlocked = unsafe { LdrUnlockLoaderLock(0, magic) };
        assert_eq!(unlocked, 0);
        assert!(held, "FDICopy would start workers under the loader lock");
        assert!(!super::sys::loader_lock_held());
    }
}
