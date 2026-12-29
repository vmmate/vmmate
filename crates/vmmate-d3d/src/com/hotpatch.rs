//! Hookable entry points for x64 overlays.
//!
//! Overlays and capture tools read a method's address from a vtable and write an x64 jump over its
//! first bytes. In the ARM64EC build those addresses are arm64 code. An x64 fast-forward sequence
//! (Microsoft's ARM64EC ABI) can be overwritten safely, and native callers skip it. lld emits one
//! as the export thunk of every function an ARM64EC DLL exports. So each covered method gets a
//! small exported wrapper (`hpe_<Interface>_<Method>`) that calls the method's original slot, and
//! the vtable slot points at the wrapper's export thunk, checked to be such a sequence; otherwise
//! the slot keeps its address. `VMMATE_D3D_HOTPATCH=0` turns all of it off.
//!
//! Two parts serve the x86-64 build too:
//! - The DXGI factory's CreateSwapChain methods. A tool may ask which module owns the address, and
//!   on Windows that is dxgi.dll. So dxgi.dll exports a body per method (scripts/build-d3d.sh, the
//!   `HOOK` lines), the slot points there, and the body calls the wrapper of the same name here.
//! - The load notice ([`before_create`]): a detour on the loader's functions misses a load that
//!   native code made, so the first creation call through a DLL shows it that DLL's load.
//!
//! The export names are neutral and stable. i686 and native arm64 processes need none of this.
//!
//! Sources:
//! - <https://learn.microsoft.com/en-us/windows/arm/arm64ec-abi>
//! - <https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-getmodulehandleexw>
//! - Wine's dlls/ntdll/signal_arm64ec.c, what a native call does with a fast-forward sequence:
//!   <https://github.com/wine-mirror/wine/blob/master/dlls/ntdll/signal_arm64ec.c>

#[cfg(target_arch = "arm64ec")]
pub(crate) use imp::*;
#[cfg(any(target_arch = "arm64ec", target_arch = "x86_64"))]
pub(crate) use shared::{before_create, factory};

#[cfg(not(target_arch = "arm64ec"))]
mod noop {
    use windows_core::IUnknown;
    pub(crate) fn swap_chain(_: &IUnknown) {}
    pub(crate) fn device9(_: *mut core::ffi::c_void) {}
    pub(crate) fn swap_chain9(_: *mut core::ffi::c_void) {}
    pub(crate) fn direct3d9(_: *mut core::ffi::c_void) {}
    pub(crate) fn queue12(_: &IUnknown) {}
}
#[cfg(not(target_arch = "arm64ec"))]
pub(crate) use noop::*;

#[cfg(not(any(target_arch = "arm64ec", target_arch = "x86_64")))]
mod noop_shared {
    pub(crate) fn factory(_: &windows_core::IUnknown) {}
    pub(crate) fn before_create(_: super::Dll, _: &'static [u8]) -> Option<usize> {
        None
    }
}
#[cfg(not(any(target_arch = "arm64ec", target_arch = "x86_64")))]
pub(crate) use noop_shared::*;

/// The system-name DLLs whose exports create Direct3D or DXGI objects.
#[derive(Clone, Copy)]
#[cfg_attr(
    not(any(target_arch = "arm64ec", target_arch = "x86_64")),
    allow(dead_code, reason = "the 64-bit x64 builds'")
)]
pub(crate) enum Dll {
    D3d8,
    D3d9,
    D3d11,
    D3d12,
    Dxgi,
}

/// Calls a creation function through its public address when the load notice just led to a detour
/// on it, and returns that call's result. `$name` is the export (a string literal), then the
/// function's type and arguments.
macro_rules! through_new_detour {
    ($dll:ident, $name:literal, $f:ty, $($a:expr),* $(,)?) => {
        if let Some(p) = $crate::com::hotpatch::before_create(
            $crate::com::hotpatch::Dll::$dll,
            concat!($name, "\0").as_bytes(),
        ) {
            // SAFETY: the export of this name and signature, with the caller's arguments.
            return unsafe { core::mem::transmute::<usize, $f>(p)($($a),*) };
        }
    };
}
pub(crate) use through_new_detour;

#[cfg_attr(
    not(any(target_arch = "arm64ec", target_arch = "x86_64")),
    allow(dead_code, reason = "the 64-bit x64 builds'")
)]
/// The x64 fast-forward sequence lld puts at each export thunk (16-byte aligned, then a
/// rel32 `jmp`), as ntdll's `arm64x_check_call` matches it.
pub(crate) const FFWD: [u8; 10] = [0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x20, 0x55, 0x5d, 0xe9];

#[cfg_attr(
    not(any(target_arch = "arm64ec", target_arch = "x86_64")),
    allow(dead_code, reason = "the 64-bit x64 builds'")
)]
/// Whether `code` (at least 14 bytes, at address `addr`) is a fast-forward sequence; the
/// address its `jmp` reaches.
pub(crate) fn ffwd_target(addr: usize, code: &[u8]) -> Option<usize> {
    if addr & 15 != 0 || code.len() < 14 || code[..10] != FFWD {
        return None;
    }
    let rel = i32::from_le_bytes([code[10], code[11], code[12], code[13]]);
    Some((addr + 14).wrapping_add_signed(rel as isize))
}

#[cfg_attr(
    not(any(target_arch = "arm64ec", target_arch = "x86_64")),
    allow(dead_code, reason = "the 64-bit x64 builds'")
)]
/// Whether `code` (at least 14 bytes, at `addr`) is one of our untouched public entry points: a
/// fast-forward thunk (ARM64EC), or the x86-64 forwarders' body, the same first nine bytes and
/// then `jmp [rip+disp32]` through the import table (scripts/build-d3d.sh).
pub(crate) fn intact(addr: usize, code: &[u8]) -> bool {
    ffwd_target(addr, code).is_some()
        || (cfg!(target_arch = "x86_64")
            && addr & 15 == 0
            && code.len() >= 14
            && code[..9] == FFWD[..9]
            && code[9..11] == [0xff, 0x25])
}

#[cfg_attr(
    not(any(target_arch = "arm64ec", target_arch = "x86_64")),
    allow(dead_code, reason = "the 64-bit x64 builds'")
)]
/// Where an x64 detour written over a thunk at `addr` jumps (`code`: its first 14 bytes):
/// `jmp rel32` (relative to the next instruction), or `jmp [rip+disp32]` (`ff 25`; the
/// pointer slot at `addr + 6 + disp32`, read through `read`: right after the instruction for
/// an absolute 14-byte jump, or elsewhere for an indirect relay). `None` for anything else or
/// an unreadable slot.
pub(crate) fn detour_target(
    addr: usize,
    code: &[u8],
    read: impl Fn(usize) -> Option<u64>,
) -> Option<usize> {
    match code {
        [0xe9, a, b, c, d, ..] => {
            Some((addr + 5).wrapping_add_signed(i32::from_le_bytes([*a, *b, *c, *d]) as isize))
        }
        [0xff, 0x25, a, b, c, d, ..] => {
            let slot =
                (addr + 6).wrapping_add_signed(i32::from_le_bytes([*a, *b, *c, *d]) as isize);
            if slot == addr + 6 && code.len() >= 14 {
                let q: [u8; 8] = code[6..14].try_into().ok()?;
                return Some(u64::from_le_bytes(q) as usize);
            }
            read(slot).map(|v| v as usize)
        }
        _ => None,
    }
}

#[cfg_attr(
    not(any(target_arch = "arm64ec", target_arch = "x86_64")),
    allow(dead_code, reason = "the 64-bit x64 builds'")
)]
/// The address that the 64-bit module loaded at `base` imports as `name` (NUL-terminated), from its
/// import address table. `read` fills a buffer from an address, or returns false.
pub(crate) fn imported(
    base: usize,
    name: &[u8],
    read: impl Fn(usize, &mut [u8]) -> bool,
) -> Option<usize> {
    const MAX_DLLS: usize = 256;
    const MAX_NAMES: usize = 1 << 16;
    let u32_at = |rva: usize| {
        let mut b = [0; 4];
        read(base.checked_add(rva)?, &mut b).then(|| u32::from_le_bytes(b) as usize)
    };
    let u64_at = |rva: usize| {
        let mut b = [0; 8];
        read(base.checked_add(rva)?, &mut b).then(|| u64::from_le_bytes(b))
    };
    let pe = u32_at(0x3c)?;
    let opt = pe.checked_add(24)?;
    // "PE\0\0", a PE32+ optional header, and an import directory in it
    if u32_at(pe)? != 0x4550 || u32_at(opt)? & 0xffff != 0x20b || u32_at(opt + 108)? < 2 {
        return None;
    }
    let dir = u32_at(opt + 120)?;
    if dir == 0 {
        return None;
    }
    let mut found = vec![0; name.len()];
    for d in (0..MAX_DLLS).map(|i| dir + i * 20) {
        let (names, dll, addresses) = (u32_at(d)?, u32_at(d + 12)?, u32_at(d + 16)?);
        if dll == 0 || addresses == 0 {
            return None;
        }
        if names == 0 {
            continue;
        }
        for i in 0..MAX_NAMES {
            let e = u64_at(names + i * 8)?;
            if e == 0 {
                break;
            }
            // (the top bit: imported by ordinal; else the address of a 2-byte hint and the name)
            let at = base.checked_add((e & 0x7fff_ffff) as usize + 2)?;
            if e >> 63 == 0 && read(at, &mut found) && found == name {
                return u64_at(addresses + i * 8).map(|v| v as usize);
            }
        }
    }
    None
}

/// What the ARM64EC and x86-64 builds share: reading code safely, the factory's methods inside
/// dxgi.dll, and the load notice.
#[cfg(any(target_arch = "arm64ec", target_arch = "x86_64"))]
mod shared {
    use core::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use windows::Win32::Foundation::{
        FreeLibrary, GetLastError, HMODULE, HWND, SetLastError, UNICODE_STRING,
    };
    use windows::Win32::Graphics::Dxgi::{IDXGIFactory2, IDXGIFactory2_Vtbl};
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleA,
        GetModuleHandleExW, GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_FLAGS, LoadLibraryExW,
    };
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows_core::{HRESULT, IUnknown, Interface, PCSTR, PCWSTR, PWSTR};

    use super::{Dll, detour_target, imported, intact};
    use crate::com::{log_line, patch_slots, saved_slot};
    use crate::loadnotice::{Gate, Host, Ledger, give_chance};

    type P = *mut c_void;

    pub(super) fn enabled() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| !std::env::var("VMMATE_D3D_HOTPATCH").is_ok_and(|v| v == "0"))
    }

    /// The module containing `addr` (not counted), or 0.
    pub(super) fn module_of(addr: usize) -> usize {
        let mut h = HMODULE::default();
        // SAFETY: GetModuleHandleExW only looks the address up; the handle is not counted.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(addr as *const u16),
                &mut h,
            )
        };
        if ok.is_ok() { h.0 as usize } else { 0 }
    }

    /// Whether the `len` bytes at `a` are committed, readable memory.
    fn readable(a: usize, len: usize) -> bool {
        use windows::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
            PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
            VirtualQuery,
        };
        let r = PAGE_READONLY.0
            | PAGE_READWRITE.0
            | PAGE_WRITECOPY.0
            | PAGE_EXECUTE_READ.0
            | PAGE_EXECUTE_READWRITE.0
            | PAGE_EXECUTE_WRITECOPY.0;
        let Some(end) = a.checked_add(len) else {
            return false;
        };
        let mut at = a;
        while at < end {
            let mut mbi = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: VirtualQuery only reads the address space map.
            let n = unsafe {
                VirtualQuery(
                    Some(at as *const c_void),
                    &mut mbi,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            let next = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
            if n == 0
                || mbi.State != MEM_COMMIT
                || mbi.Protect.0 & r == 0
                || mbi.Protect.0 & PAGE_GUARD.0 != 0
                || next <= at
            {
                return false;
            }
            at = next;
        }
        a != 0
    }

    /// The 8 bytes at `a` when they are committed, readable memory (a detour's pointer slot).
    fn read_u64(a: usize) -> Option<u64> {
        // SAFETY: committed readable memory (checked just now); any alignment.
        readable(a, 8).then(|| unsafe { core::ptr::read_unaligned(a as *const u64) })
    }

    /// The first 14 bytes of the function at `p` when they are committed, readable memory. Read
    /// volatile: an x64 hooker in another thread may be rewriting them (the compiler must neither
    /// cache nor tear the reads).
    pub(super) fn entry_bytes(p: usize) -> Option<[u8; 14]> {
        readable(p, 14).then(|| {
            // SAFETY: committed readable memory (checked just now), read only, byte by byte.
            core::array::from_fn(|i| unsafe { core::ptr::read_volatile((p + i) as *const u8) })
        })
    }

    fn hex(code: &[u8]) -> String {
        code.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Logs once (`seen`) that x64 code detoured the entry point `at` finds. `name` ends in NUL.
    pub(super) fn watch(at: impl Fn() -> Option<usize>, name: &str, seen: &AtomicBool) {
        if seen.load(Ordering::Relaxed) {
            return;
        }
        let Some(p) = at() else { return };
        let Some(code) = entry_bytes(p) else { return };
        if intact(p, &code) {
            return;
        }
        // logged once the detour decodes (a hooker caught mid-write is looked at again on a
        // later check)
        let Some(to) = detour_target(p, &code, read_u64) else {
            return;
        };
        if seen.swap(true, Ordering::Relaxed) {
            return;
        }
        log_line(&format!(
            "hotpatch: {} detoured by x64 code ({}) to {to:#x} in {}",
            name.trim_end_matches('\0'),
            hex(&code),
            module_name(to)
        ));
    }

    /// Logs once per process, at the first IDirect3D9 / DXGI factory, what an x64 hooker left at
    /// the system-name entry points (d3d9.dll!Direct3DCreate9 & co. are real bodies whose x64
    /// view is a fast-forward thunk): "intact" or "detoured ... to <target> in <module>". A
    /// module not loaded in the process is skipped.
    #[cfg_attr(
        not(target_arch = "arm64ec"),
        allow(dead_code, reason = "the ARM64EC build's")
    )]
    pub(super) fn watch_exports() {
        static DONE: AtomicBool = AtomicBool::new(false);
        if DONE.swap(true, Ordering::Relaxed) {
            return;
        }
        const ENTRIES: [(&[u8], &[u8]); 6] = [
            (b"d3d9.dll\0", b"Direct3DCreate9\0"),
            (b"d3d9.dll\0", b"Direct3DCreate9Ex\0"),
            (b"dxgi.dll\0", b"CreateDXGIFactory1\0"),
            (b"dxgi.dll\0", b"CreateDXGIFactory2\0"),
            (b"d3d11.dll\0", b"D3D11CreateDevice\0"),
            (b"d3d11.dll\0", b"D3D11CreateDeviceAndSwapChain\0"),
        ];
        let text = |b: &[u8]| String::from_utf8_lossy(&b[..b.len() - 1]).into_owned();
        for (dll, name) in ENTRIES {
            // SAFETY: NUL-terminated names; the handle is not counted (no load).
            let Ok(h) = (unsafe { GetModuleHandleA(PCSTR(dll.as_ptr())) }) else {
                continue;
            };
            let Some(p) = proc_in(h, name) else { continue };
            let Some(code) = entry_bytes(p) else { continue };
            let what = if intact(p, &code) {
                "intact (fast-forward thunk)".to_string()
            } else {
                let to = detour_target(p, &code, read_u64);
                format!(
                    "detoured by x64 code ({}) to {to:#x?} in {}",
                    hex(&code),
                    module_name(to.unwrap_or(0))
                )
            };
            log_line(&format!("hotpatch: {}!{} {what}", text(dll), text(name)));
        }
    }

    /// The file name of the module containing `addr`, or "".
    fn module_name(addr: usize) -> String {
        let m = if addr == 0 { 0 } else { module_of(addr) };
        if m == 0 {
            return String::new();
        }
        let mut buf = [0u16; 260];
        // SAFETY: a loaded module's handle and our buffer.
        let n = unsafe { GetModuleFileNameW(Some(HMODULE(m as P)), &mut buf) } as usize;
        String::from_utf16_lossy(&buf[..n.min(buf.len())])
    }

    /// Export `name` (NUL-terminated) of the loaded module `m`.
    fn proc_in(m: HMODULE, name: &[u8]) -> Option<usize> {
        debug_assert!(name.ends_with(b"\0"));
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(m, PCSTR(name.as_ptr())) }.map(|p| p as usize)
    }

    /// The full path of `dll` in the system directory, NUL-terminated. A bare name could find an
    /// app's own DLL of that name instead.
    fn system_path(dll: &str) -> Option<Vec<u16>> {
        let mut buf = [0u16; 260];
        // SAFETY: our buffer.
        let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if n == 0 || n >= buf.len() {
            return None;
        }
        let mut v = buf[..n].to_vec();
        v.push(u16::from(b'\\'));
        v.extend(dll.encode_utf16());
        v.push(0);
        Some(v)
    }

    /// Whether `m`'s body `name` (NUL-terminated) calls the copy of this crate that this code is
    /// part of. A program may contain a copy of its own beside the installed DLLs: each copy has its
    /// own objects and saved originals, so a body that calls another copy must never serve ours.
    fn calls_us(m: HMODULE, name: &[u8]) -> bool {
        static HERE: u8 = 0;
        let me = module_of(&raw const HERE as usize);
        let to = imported(m.0 as usize, name, |at, buf| {
            if !readable(at, buf.len()) {
                return false;
            }
            // SAFETY: committed readable memory (checked just now) and our buffer of that length.
            unsafe {
                core::ptr::copy_nonoverlapping(at as *const u8, buf.as_mut_ptr(), buf.len());
            }
            true
        });
        me != 0 && to.is_some_and(|to| module_of(to) == me)
    }

    /// Says once per `said` that `dll`'s body `name` serves another copy ([`calls_us`]), so
    /// overlays find nothing of ours there.
    fn not_ours(said: &AtomicBool, dll: &str, name: &[u8]) {
        if !said.swap(true, Ordering::Relaxed) {
            log_line(&format!(
                "hotpatch: {dll}!{} does not import this copy of the crate: not used",
                String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name))
            ));
        }
    }

    // ------------------------------------------------------------ the factory's methods

    /// The system directory's dxgi.dll, loaded when it is not yet (Windows' d3d11.dll always
    /// brings it): a program that only calls D3D11CreateDevice reaches the factory too.
    fn dxgi() -> Option<HMODULE> {
        static TRIED: AtomicBool = AtomicBool::new(false);
        let path = system_path("dxgi.dll")?;
        let path = PCWSTR(path.as_ptr());
        // SAFETY: a NUL-terminated path; the handle is not counted.
        if let Ok(m) = unsafe { GetModuleHandleW(path) } {
            return Some(m);
        }
        // Once, and not under a lock: a detour the load runs into may create a factory itself.
        if TRIED.swap(true, Ordering::Relaxed) {
            return None;
        }
        // SAFETY: as above; the reference is kept for the process's lifetime.
        unsafe { LoadLibraryExW(path, None, LOAD_LIBRARY_FLAGS(0)) }.ok()
    }

    /// dxgi.dll's body `name` (NUL-terminated), when it is untouched x64 code inside dxgi.dll that
    /// calls this copy's wrapper.
    fn dxgi_entry(m: HMODULE, name: &[u8]) -> Option<usize> {
        static SAID: AtomicBool = AtomicBool::new(false);
        let p = proc_in(m, name)?;
        if module_of(p) != m.0 as usize || !intact(p, &entry_bytes(p)?) {
            return None;
        }
        if !calls_us(m, name) {
            not_ours(&SAID, Dll::Dxgi.file(), name);
            return None;
        }
        Some(p)
    }

    macro_rules! factory_methods {
        ($( $exp:ident / [$($method:tt)+] / $orig:ident / $entry:ident ( $($a:ident : $t:ty),* ); )*) => {
            $(
                static $orig: AtomicUsize = AtomicUsize::new(0);
                /// The slot's address in dxgi.dll, once installed.
                static $entry: AtomicUsize = AtomicUsize::new(0);
                #[unsafe(no_mangle)]
                #[allow(non_snake_case, reason = "named after the COM interface and method")]
                unsafe extern "system" fn $exp(this: P, $($a: $t),*) -> HRESULT {
                    static SEEN: AtomicBool = AtomicBool::new(false);
                    watch(
                        || Some($entry.load(Ordering::Relaxed)).filter(|&p| p != 0),
                        stringify!($exp),
                        &SEEN,
                    );
                    // SAFETY: the slot's original, saved before the slot pointed here; same
                    // signature, the caller's arguments.
                    unsafe {
                        core::mem::transmute::<
                            usize,
                            unsafe extern "system" fn(P, $($t),*) -> HRESULT,
                        >(saved_slot(&$orig))(this, $($a),*)
                    }
                }
            )*
            /// The methods' addresses in dxgi.dll, all of them or none.
            fn factory_slots(m: HMODULE) -> Option<Vec<(usize, usize, &'static AtomicUsize)>> {
                let v = vec![$({
                    let p = dxgi_entry(m, concat!(stringify!($exp), "\0").as_bytes())?;
                    (core::mem::offset_of!(IDXGIFactory2_Vtbl, $($method)+), p, &$orig)
                }),*];
                let mut p = v.iter().map(|s| s.1);
                $( $entry.store(p.next()?, Ordering::Relaxed); )*
                Some(v)
            }
        };
    }

    // IDXGIFactory / 2 (one vtable: IDXGIFactory7, whose first part is IDXGIFactory2's)
    factory_methods! {
        hpe_IDXGIFactory_CreateSwapChain / [base__.base__.CreateSwapChain] / FAC_CREATE / FAC_CREATE_AT
            (dev: P, d: P, out: P);
        hpe_IDXGIFactory2_CreateSwapChainForHwnd / [CreateSwapChainForHwnd] / FAC_HWND / FAC_HWND_AT
            (dev: P, w: HWND, d: P, fs: P, o: P, out: P);
        hpe_IDXGIFactory2_CreateSwapChainForCoreWindow / [CreateSwapChainForCoreWindow] / FAC_CORE / FAC_CORE_AT
            (dev: P, w: P, d: P, o: P, out: P);
        hpe_IDXGIFactory2_CreateSwapChainForComposition / [CreateSwapChainForComposition] / FAC_COMP / FAC_COMP_AT
            (dev: P, d: P, o: P, out: P);
    }

    /// Points the factory's CreateSwapChain methods at their bodies in dxgi.dll. Any doubt leaves
    /// every slot as it is.
    pub(crate) fn factory(o: &IUnknown) {
        static DONE: AtomicBool = AtomicBool::new(false);
        #[cfg(target_arch = "arm64ec")]
        watch_exports();
        if DONE.load(Ordering::Acquire) || !enabled() {
            return;
        }
        let Ok(i) = o.cast::<IDXGIFactory2>() else {
            return;
        };
        let Some(m) = dxgi() else { return };
        let Some(slots) = factory_slots(m) else {
            return;
        };
        // dxgi.dll must outlive every factory now
        let mut pinned = HMODULE::default();
        // SAFETY: an address inside dxgi.dll.
        let pin = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                PCWSTR(slots[0].1 as *const u16),
                &mut pinned,
            )
        };
        if pin.is_err() {
            return;
        }
        patch_slots(i.as_raw(), &slots);
        DONE.store(true, Ordering::Release);
    }

    /// This test program is a second copy of the crate beside the installed DLLs. Its factory must
    /// keep its own methods; bodies in dxgi.dll would call the installed copy, which never saved
    /// this copy's originals. Needs the installed dxgi.dll to show anything.
    #[cfg(test)]
    #[test]
    fn a_second_copy_keeps_its_own_factory_methods() {
        let f = crate::com::new_factory();
        let Some(m) = dxgi() else { return };
        assert!(!calls_us(m, b"hpe_IDXGIFactory2_CreateSwapChainForHwnd\0"));
        assert!(!calls_us(m, b"CreateDXGIFactory1\0"));
        let v = Interface::vtable(&f);
        let me = module_of(a_second_copy_keeps_its_own_factory_methods as *const () as usize);
        for p in [
            v.base__.base__.CreateSwapChain as *const () as usize,
            v.CreateSwapChainForHwnd as *const () as usize,
            v.CreateSwapChainForCoreWindow as *const () as usize,
            v.CreateSwapChainForComposition as *const () as usize,
        ] {
            assert_eq!(module_of(p), me);
        }
    }

    // ------------------------------------------------------------ the load notice

    impl Dll {
        fn file(self) -> &'static str {
            match self {
                Dll::D3d8 => "d3d8.dll",
                Dll::D3d9 => "d3d9.dll",
                Dll::D3d11 => "d3d11.dll",
                Dll::D3d12 => "d3d12.dll",
                Dll::Dxgi => "dxgi.dll",
            }
        }
    }

    /// The loader functions a detour may sit on. ntdll's first: every load a program asks for
    /// ends there.
    const LOADERS: [(&[u8], &[u8], Shape); 9] = [
        (b"ntdll.dll\0", b"LdrLoadDll\0", Shape::Ldr),
        (b"kernelbase.dll\0", b"LoadLibraryExW\0", Shape::ExW),
        (b"kernel32.dll\0", b"LoadLibraryExW\0", Shape::ExW),
        (b"kernelbase.dll\0", b"LoadLibraryW\0", Shape::W),
        (b"kernel32.dll\0", b"LoadLibraryW\0", Shape::W),
        (b"kernelbase.dll\0", b"LoadLibraryExA\0", Shape::ExA),
        (b"kernel32.dll\0", b"LoadLibraryExA\0", Shape::ExA),
        (b"kernelbase.dll\0", b"LoadLibraryA\0", Shape::A),
        (b"kernel32.dll\0", b"LoadLibraryA\0", Shape::A),
    ];

    #[derive(Clone, Copy)]
    enum Shape {
        Ldr,
        ExW,
        W,
        ExA,
        A,
    }

    /// Loader function `i`'s public address (looked up once: these modules never go away).
    fn loader(i: usize) -> Option<usize> {
        static AT: [AtomicUsize; LOADERS.len()] = [const { AtomicUsize::new(0) }; LOADERS.len()];
        let p = AT[i].load(Ordering::Relaxed);
        if p != 0 {
            return Some(p);
        }
        let (dll, name, _) = LOADERS[i];
        // SAFETY: a NUL-terminated name; the handle is not counted.
        let m = unsafe { GetModuleHandleA(PCSTR(dll.as_ptr())) }.ok()?;
        let p = proc_in(m, name)?;
        AT[i].store(p, Ordering::Relaxed);
        Some(p)
    }

    /// Whether `addr` is in one of the loader's own modules: a system function that starts with a
    /// jump into another system module is no detour.
    fn in_loader_module(addr: usize) -> bool {
        let m = module_of(addr);
        m != 0
            && [&b"ntdll.dll\0"[..], b"kernelbase.dll\0", b"kernel32.dll\0"]
                .iter()
                .any(|n| {
                    // SAFETY: a NUL-terminated name; the handle is not counted.
                    let h = unsafe { GetModuleHandleA(PCSTR(n.as_ptr())) };
                    h.is_ok_and(|h| h.0 as usize == m)
                })
    }

    struct Creation {
        /// The DLL's full path, NUL-terminated.
        path: Vec<u16>,
        /// The creation function's public address.
        entry: usize,
    }

    impl Host for Creation {
        fn creation_detoured(&self) -> bool {
            // (unreadable counts as detoured: then nothing is done)
            entry_bytes(self.entry).is_none_or(|c| !intact(self.entry, &c))
        }

        fn loader_detour(&self, i: usize) -> Option<usize> {
            let p = loader(i)?;
            // (kernel32 may export kernelbase's function itself: one detour, not two)
            if (0..i).any(|j| loader(j) == Some(p)) {
                return None;
            }
            let to = detour_target(p, &entry_bytes(p)?, read_u64)?;
            (!in_loader_module(to)).then_some(to)
        }

        fn load_through(&self, i: usize) {
            let Some(p) = loader(i) else { return };
            let (dll, name, shape) = LOADERS[i];
            let wide = PCWSTR(self.path.as_ptr());
            let narrow: Vec<u8> = self.path.iter().map(|&c| c as u8).collect();
            if matches!(shape, Shape::ExA | Shape::A) && self.path.iter().any(|&c| c > 0x7f) {
                return;
            }
            let mut m: P = core::ptr::null_mut();
            // SAFETY: the function at `p` has the shape's signature (Win32 and ntdll's loader);
            // the strings are NUL-terminated and outlive the call. The library is loaded already,
            // so this only takes a reference, which FreeLibrary gives back.
            unsafe {
                match shape {
                    Shape::Ldr => {
                        let bytes = ((self.path.len() - 1) * 2) as u16;
                        let n = UNICODE_STRING {
                            Length: bytes,
                            MaximumLength: bytes + 2,
                            Buffer: PWSTR(self.path.as_ptr().cast_mut()),
                        };
                        type F = unsafe extern "system" fn(
                            PCWSTR,
                            *const u32,
                            *const UNICODE_STRING,
                            *mut P,
                        ) -> i32;
                        let f = core::mem::transmute::<usize, F>(p);
                        if f(PCWSTR::null(), core::ptr::null(), &n, &mut m) < 0 {
                            m = core::ptr::null_mut();
                        }
                    }
                    Shape::ExW => {
                        type F = unsafe extern "system" fn(PCWSTR, P, u32) -> P;
                        m = core::mem::transmute::<usize, F>(p)(wide, core::ptr::null_mut(), 0);
                    }
                    Shape::W => {
                        type F = unsafe extern "system" fn(PCWSTR) -> P;
                        m = core::mem::transmute::<usize, F>(p)(wide);
                    }
                    Shape::ExA => {
                        type F = unsafe extern "system" fn(*const u8, P, u32) -> P;
                        let f = core::mem::transmute::<usize, F>(p);
                        m = f(narrow.as_ptr(), core::ptr::null_mut(), 0);
                    }
                    Shape::A => {
                        type F = unsafe extern "system" fn(*const u8) -> P;
                        m = core::mem::transmute::<usize, F>(p)(narrow.as_ptr());
                    }
                }
                if !m.is_null() {
                    let _ = FreeLibrary(HMODULE(m));
                }
            }
            let text = |b: &[u8]| String::from_utf8_lossy(&b[..b.len() - 1]).into_owned();
            log_line(&format!(
                "hotpatch: showed the load of {} to the detour on {}!{}",
                String::from_utf16_lossy(&self.path[..self.path.len() - 1]),
                text(dll),
                text(name)
            ));
        }

        fn pause(&self) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Runs first in every export of `dll` that creates objects (`name`, NUL-terminated): when a
    /// detour sits on the loader, its owner sees the DLL's load now (`crate::loadnotice`). Returns
    /// the export's public address when that led to a detour on it, for the caller to call.
    pub(crate) fn before_create(dll: Dll, name: &'static [u8]) -> Option<usize> {
        static GATE: Gate = Gate::new();
        static TOLD: [Ledger<{ LOADERS.len() }>; 5] = [const { Ledger::new() }; 5];
        if !enabled() {
            return None;
        }
        // SAFETY: thread-local state only.
        let err = unsafe { GetLastError() };
        let run = || {
            let path = system_path(dll.file())?;
            // SAFETY: a NUL-terminated path; the handle is not counted.
            let m = unsafe { GetModuleHandleW(PCWSTR(path.as_ptr())) }.ok()?;
            let entry = proc_in(m, name)?;
            // (another DLL's function under this name, a forwarder's target: not ours to judge)
            if module_of(entry) != m.0 as usize {
                return None;
            }
            // (it creates another copy's objects: a call to our copy must not end there)
            if !calls_us(m, name) {
                static SAID: AtomicBool = AtomicBool::new(false);
                not_ours(&SAID, dll.file(), name);
                return None;
            }
            // SAFETY: no arguments.
            let thread = unsafe { GetCurrentThreadId() };
            give_chance(
                &GATE,
                &TOLD[dll as usize],
                thread,
                &Creation { path, entry },
            )
            .then_some(entry)
        };
        let r = run();
        // SAFETY: as above.
        unsafe { SetLastError(err) };
        r
    }
}

#[cfg(target_arch = "arm64ec")]
mod imp {
    use core::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

    use windows::Win32::Foundation::{HMODULE, HWND, RECT};
    use windows::Win32::Graphics::Direct3D9::{
        IDirect3D9Ex_Vtbl, IDirect3DDevice9Ex_Vtbl, IDirect3DSwapChain9Ex_Vtbl,
    };
    use windows::Win32::Graphics::Direct3D12::{ID3D12CommandQueue, ID3D12CommandQueue_Vtbl};
    use windows::Win32::Graphics::Dxgi::{IDXGISwapChain4, IDXGISwapChain4_Vtbl};
    use windows::Win32::System::LibraryLoader::GetProcAddress;
    use windows_core::{HRESULT, IUnknown, Interface, PCSTR};

    use super::shared::{enabled, entry_bytes, module_of, watch, watch_exports};
    use crate::com::{patch_slots, saved_slot};

    type P = *mut c_void;

    /// One wrapper per hookable method: `$exp` (exported, so lld gives it an x64 export
    /// thunk) calls the slot's original, saved in `$orig` by `patch_slots`.
    macro_rules! wrappers {
        ($( $exp:ident / $orig:ident ( $($a:ident : $t:ty),* ) -> $r:ty; )*) => {$(
            static $orig: AtomicUsize = AtomicUsize::new(0);
            #[unsafe(no_mangle)]
            #[allow(non_snake_case, clippy::unused_unit, reason = "named after the COM interface and method")]
            unsafe extern "system" fn $exp(this: P, $($a: $t),*) -> $r {
                static CALLS: AtomicU32 = AtomicU32::new(0);
                static SEEN: AtomicBool = AtomicBool::new(false);
                if CALLS.fetch_add(1, Ordering::Relaxed) & 1023 == 0 {
                    let name = concat!(stringify!($exp), "\0");
                    watch(|| export(name.as_bytes()), name, &SEEN);
                }
                // SAFETY: the slot's original, saved before the slot pointed here; same
                // signature, the caller's arguments.
                unsafe {
                    core::mem::transmute::<usize, unsafe extern "system" fn(P, $($t),*) -> $r>(
                        saved_slot(&$orig),
                    )(this, $($a),*)
                }
            }
        )*};
    }

    wrappers! {
        // IDXGISwapChain / 1 / 3 (one vtable: IDXGISwapChain4)
        hpe_IDXGISwapChain_Present / SC_PRESENT (sync: u32, flags: u32) -> HRESULT;
        hpe_IDXGISwapChain_SetFullscreenState / SC_SETFS (fs: i32, out: P) -> HRESULT;
        hpe_IDXGISwapChain_ResizeBuffers / SC_RESIZE (n: u32, w: u32, h: u32, f: i32, fl: u32) -> HRESULT;
        hpe_IDXGISwapChain_ResizeTarget / SC_RESIZE_TARGET (d: P) -> HRESULT;
        hpe_IDXGISwapChain1_Present1 / SC_PRESENT1 (sync: u32, flags: u32, p: P) -> HRESULT;
        hpe_IDXGISwapChain3_ResizeBuffers1 / SC_RESIZE1 (n: u32, w: u32, h: u32, f: i32, fl: u32, mask: P, q: P) -> HRESULT;
        // IDirect3D9 / Ex
        hpe_IDirect3D9_CreateDevice / D9_CREATE (a: u32, t: i32, w: HWND, b: u32, pp: P, out: P) -> HRESULT;
        hpe_IDirect3D9Ex_CreateDeviceEx / D9_CREATE_EX (a: u32, t: i32, w: HWND, b: u32, pp: P, m: P, out: P) -> HRESULT;
        // IDirect3DDevice9 / Ex
        hpe_IDirect3DDevice9_Reset / DEV9_RESET (pp: P) -> HRESULT;
        hpe_IDirect3DDevice9_Present / DEV9_PRESENT (s: *const RECT, d: *const RECT, w: HWND, r: P) -> HRESULT;
        hpe_IDirect3DDevice9_EndScene / DEV9_ENDSCENE () -> HRESULT;
        hpe_IDirect3DDevice9Ex_PresentEx / DEV9_PRESENT_EX (s: *const RECT, d: *const RECT, w: HWND, r: P, f: u32) -> HRESULT;
        hpe_IDirect3DDevice9Ex_ResetEx / DEV9_RESET_EX (pp: P, m: P) -> HRESULT;
        // IDirect3DSwapChain9
        hpe_IDirect3DSwapChain9_Present / SC9_PRESENT (s: *const RECT, d: *const RECT, w: HWND, r: P, f: u32) -> HRESULT;
        // ID3D12CommandQueue
        hpe_ID3D12CommandQueue_ExecuteCommandLists / Q12_EXEC (n: u32, l: P) -> ();
    }

    /// The address of this module's export `name` (NUL-terminated).
    fn export(name: &[u8]) -> Option<usize> {
        static ME: OnceLock<usize> = OnceLock::new();
        let me = *ME.get_or_init(|| module_of(core::ptr::from_ref(&ME) as usize));
        if me == 0 {
            return None;
        }
        // SAFETY: our own loaded module and a NUL-terminated name.
        Some(unsafe { GetProcAddress(HMODULE(me as P), PCSTR(name.as_ptr())) }? as usize)
    }

    /// This module's export `name` (NUL-terminated) when it is an x64 fast-forward thunk.
    fn thunk(name: &[u8]) -> Option<usize> {
        let p = export(name)?;
        super::ffwd_target(p, &entry_bytes(p)?).map(|_| p)
    }

    /// Points each `(vtable offset, export name, original)` slot of `iface` at the export's
    /// fast-forward thunk (once per object type, as `patch_slots` does).
    fn install(iface: P, slots: &[(usize, &[u8], &'static AtomicUsize)]) {
        if !enabled() {
            return;
        }
        let v: Vec<(usize, usize, &AtomicUsize)> = slots
            .iter()
            .filter_map(|&(off, name, orig)| thunk(name).map(|t| (off, t, orig)))
            .collect();
        patch_slots(iface, &v);
    }

    macro_rules! off {
        ($vt:ty, $($f:tt)+) => { core::mem::offset_of!($vt, $($f)+) };
    }

    pub(crate) fn swap_chain(o: &IUnknown) {
        let Ok(i) = o.cast::<IDXGISwapChain4>() else {
            return;
        };
        type V = IDXGISwapChain4_Vtbl;
        install(
            i.as_raw(),
            &[
                (
                    off!(V, base__.base__.base__.base__.Present),
                    b"hpe_IDXGISwapChain_Present\0",
                    &SC_PRESENT,
                ),
                (
                    off!(V, base__.base__.base__.base__.SetFullscreenState),
                    b"hpe_IDXGISwapChain_SetFullscreenState\0",
                    &SC_SETFS,
                ),
                (
                    off!(V, base__.base__.base__.base__.ResizeBuffers),
                    b"hpe_IDXGISwapChain_ResizeBuffers\0",
                    &SC_RESIZE,
                ),
                (
                    off!(V, base__.base__.base__.base__.ResizeTarget),
                    b"hpe_IDXGISwapChain_ResizeTarget\0",
                    &SC_RESIZE_TARGET,
                ),
                (
                    off!(V, base__.base__.base__.Present1),
                    b"hpe_IDXGISwapChain1_Present1\0",
                    &SC_PRESENT1,
                ),
                (
                    off!(V, base__.ResizeBuffers1),
                    b"hpe_IDXGISwapChain3_ResizeBuffers1\0",
                    &SC_RESIZE1,
                ),
            ],
        );
    }

    /// Direct3D 9 objects take their interface pointer itself: a non-Ex IDirect3D9 (or a device
    /// made from one) refuses QueryInterface for the Ex interface, but its vtable is the Ex one.
    pub(crate) fn direct3d9(i: P) {
        watch_exports();
        type V = IDirect3D9Ex_Vtbl;
        install(
            i,
            &[
                (
                    off!(V, base__.CreateDevice),
                    b"hpe_IDirect3D9_CreateDevice\0",
                    &D9_CREATE,
                ),
                (
                    off!(V, CreateDeviceEx),
                    b"hpe_IDirect3D9Ex_CreateDeviceEx\0",
                    &D9_CREATE_EX,
                ),
            ],
        );
    }

    pub(crate) fn device9(i: P) {
        type V = IDirect3DDevice9Ex_Vtbl;
        install(
            i,
            &[
                (
                    off!(V, base__.Reset),
                    b"hpe_IDirect3DDevice9_Reset\0",
                    &DEV9_RESET,
                ),
                (
                    off!(V, base__.Present),
                    b"hpe_IDirect3DDevice9_Present\0",
                    &DEV9_PRESENT,
                ),
                (
                    off!(V, base__.EndScene),
                    b"hpe_IDirect3DDevice9_EndScene\0",
                    &DEV9_ENDSCENE,
                ),
                (
                    off!(V, PresentEx),
                    b"hpe_IDirect3DDevice9Ex_PresentEx\0",
                    &DEV9_PRESENT_EX,
                ),
                (
                    off!(V, ResetEx),
                    b"hpe_IDirect3DDevice9Ex_ResetEx\0",
                    &DEV9_RESET_EX,
                ),
            ],
        );
    }

    pub(crate) fn swap_chain9(i: P) {
        type V = IDirect3DSwapChain9Ex_Vtbl;
        install(
            i,
            &[(
                off!(V, base__.Present),
                b"hpe_IDirect3DSwapChain9_Present\0",
                &SC9_PRESENT,
            )],
        );
    }

    pub(crate) fn queue12(o: &IUnknown) {
        let Ok(i) = o.cast::<ID3D12CommandQueue>() else {
            return;
        };
        type V = ID3D12CommandQueue_Vtbl;
        install(
            i.as_raw(),
            &[(
                off!(V, ExecuteCommandLists),
                b"hpe_ID3D12CommandQueue_ExecuteCommandLists\0",
                &Q12_EXEC,
            )],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffwd_decodes_the_jump() {
        let mut c = FFWD.to_vec();
        c.extend_from_slice(&(-0x100i32).to_le_bytes());
        assert_eq!(ffwd_target(0x1000, &c), Some(0x1000 + 14 - 0x100));
        assert_eq!(ffwd_target(0x1008, &c), None, "unaligned");
        c[0] = 0xe9;
        assert_eq!(ffwd_target(0x1000, &c), None, "patched");
    }

    #[test]
    fn untouched_entries_are_recognised() {
        let mut thunk = FFWD.to_vec();
        thunk.extend_from_slice(&0x40i32.to_le_bytes());
        assert!(intact(0x1000, &thunk));
        // the x86-64 forwarders' body counts in the x86-64 build only
        let mut body = FFWD[..9].to_vec();
        body.extend_from_slice(&[0xff, 0x25, 1, 2, 3]);
        assert_eq!(intact(0x1000, &body), cfg!(target_arch = "x86_64"));
        assert!(!intact(0x1008, &body), "unaligned");
        // a 5-byte and a 14-byte jump over either
        for c in [&mut thunk, &mut body] {
            c[..5].copy_from_slice(&[0xe9, 0, 1, 0, 0]);
            assert!(!intact(0x1000, c));
            c[..6].copy_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
            assert!(!intact(0x1000, c));
        }
    }

    /// A loaded image at `BASE` that imports by ordinal, `Other` and `Wanted` from one DLL and
    /// `Last` from a second one.
    const BASE: usize = 0x1_0000;
    fn image() -> Vec<u8> {
        let mut m = vec![0; 0x800];
        let mut put = |at: usize, b: &[u8]| m[at..at + b.len()].copy_from_slice(b);
        put(0x3c, &0x80u32.to_le_bytes());
        put(0x80, b"PE\0\0");
        put(0x98, &0x20bu16.to_le_bytes());
        put(0x98 + 108, &16u32.to_le_bytes());
        put(0x98 + 120, &0x200u32.to_le_bytes());
        for (d, names, addresses) in [(0x200, 0x300u32, 0x400u32), (0x214, 0x340, 0x440)] {
            put(d, &names.to_le_bytes());
            put(d + 12, &0x600u32.to_le_bytes());
            put(d + 16, &addresses.to_le_bytes());
        }
        for (i, e) in [(1u64 << 63) | 7, 0x500, 0x520].into_iter().enumerate() {
            put(0x300 + i * 8, &e.to_le_bytes());
            put(0x400 + i * 8, &(0x7000 + i as u64).to_le_bytes());
        }
        put(0x340, &0x540u64.to_le_bytes());
        put(0x440, &0x8000u64.to_le_bytes());
        put(0x502, b"Other\0");
        put(0x522, b"Wanted\0");
        put(0x542, b"Last\0");
        m
    }
    fn import_of(m: &[u8], name: &[u8]) -> Option<usize> {
        imported(BASE, name, |at, buf| {
            let from = at.checked_sub(BASE).and_then(|o| m.get(o..o + buf.len()));
            from.is_some_and(|b| {
                buf.copy_from_slice(b);
                true
            })
        })
    }

    #[test]
    fn an_import_is_found_by_name() {
        let m = image();
        assert_eq!(import_of(&m, b"Other\0"), Some(0x7001));
        assert_eq!(import_of(&m, b"Wanted\0"), Some(0x7002));
        assert_eq!(import_of(&m, b"Last\0"), Some(0x8000), "the second DLL");
        assert_eq!(import_of(&m, b"Want\0"), None);
        assert_eq!(import_of(&m, b"Missing\0"), None);
    }

    #[test]
    fn a_damaged_image_has_no_imports() {
        for (at, b) in [
            (0x80, 0u8),        // no PE signature
            (0x98, 0),          // not PE32+
            (0x3e, 0xff),       // the header outside the image
            (0x98 + 122, 0xff), // the directory outside the image
        ] {
            let mut m = image();
            m[at] = b;
            assert_eq!(import_of(&m, b"Wanted\0"), None, "{at:#x}");
        }
        assert_eq!(import_of(&[], b"Wanted\0"), None);
    }

    #[test]
    fn detours_decode() {
        let none = |_| None;
        let mut c = vec![0xe9];
        c.extend_from_slice(&0x200i32.to_le_bytes());
        c.resize(14, 0xcc);
        assert_eq!(detour_target(0x1000, &c, none), Some(0x1000 + 5 + 0x200));
        // jmp [rip+0] with the target right after it
        #[cfg(target_pointer_width = "64")]
        const ABS: usize = 0x7ff1_2345_6789;
        #[cfg(target_pointer_width = "32")]
        const ABS: usize = 0x7ff1_2345;
        let mut c = vec![0xff, 0x25, 0, 0, 0, 0];
        c.extend_from_slice(&(ABS as u64).to_le_bytes());
        assert_eq!(detour_target(0x1000, &c, none), Some(ABS));
        // indirect jmp [rip+disp32]: the slot at p + 6 + disp
        let mut c = vec![0xff, 0x25];
        c.extend_from_slice(&(-0x40i32).to_le_bytes());
        c.resize(14, 0xcc);
        let slot = 0x1000 + 6 - 0x40;
        let read = |a| (a == slot).then_some(0xdead_0000u64);
        assert_eq!(detour_target(0x1000, &c, read), Some(0xdead_0000));
        assert_eq!(detour_target(0x1000, &c, none), None, "unreadable slot");
        assert_eq!(detour_target(0x1000, &[0x90; 14], none), None);
    }
}
