//! vmmate's sppc.dll, the Software Licensing client, in Rust: an honest local licence
//! store for the SL* functions Office Click-to-Run's `Integrator.exe /License` calls (it
//! delay-loads osppc.dll, which resolves to sppc.dll: SLOpen, SLInstallLicense, SLGetSLIDList,
//! SLGetLicenseInformation, SLInstallProofOfPurchase, SLGetPKeyInformation, SLConsumeRight, ...).
//! Wine has these as stubs only.
//!
//! What it does (Microsoft's slpublic.h documentation; no Wine code): licence files go into a
//! per-environment store (`%ProgramData%\vmmate\spp`, see [`store`]), queries answer what the
//! installed files declare (licence, file, SKU and application ids, infoStr values), and the
//! licensing state is reported as it is: every SKU UNLICENSED, SLConsumeRight never grants a
//! right, policies are unavailable (SL_E_RIGHT_NOT_CONSUMED). What it never does: evaluate XrML
//! policy, check signatures, decode or validate product keys, store a full key, compute grace,
//! fake an activated or genuine state, or contact any server (no network activation API is
//! implemented here; those stay Wine's).
//!
//! Every other export forwards to Wine's sppc (`sppc_wine.dll`), and each implemented one obeys
//! `VMMATE_SPPC_WINE` (kill switch) and `VMMATE_MODSTATS` (crates/vmmate-modrt). Tracing (off by
//! default): `VMMATE_SPPC_TRACE=1`, or a file `trace.on` in the store directory, makes every call
//! append a line to `trace-<pid>.log` there (1 MiB per process).
//!
//! Sources of the "ActivePlugins" answer of SLGetServiceInformation:
//! - value names, the double NUL, LocalFree and the error codes:
//!   <https://learn.microsoft.com/en-us/windows/win32/api/slpublic/nf-slpublic-slgetserviceinformation>
//! - the value types: <https://learn.microsoft.com/en-us/windows/win32/api/slpublic/ne-slpublic-sldatatype>
//! - the number of SL_DATA_MULTI_SZ, which that page leaves out: slpublic.h in mingw-w64
//!   (<https://github.com/mingw-w64/mingw-w64>) and Wine (<https://github.com/wine-mirror/wine>)

#![cfg_attr(
    not(windows),
    allow(unused, reason = "the exports exist on Windows targets only")
)]

pub mod guid;
pub mod hr;
pub mod store;
pub mod xrml;

#[cfg(test)]
mod tests;

pub use guid::Guid;

/// SL_LICENSING_STATUS (40 bytes on every target: the UINT64 is 8-aligned on x86 too).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LicensingStatus {
    pub sku: Guid,
    pub status: u32,
    pub grace_minutes: u32,
    pub total_grace_days: u32,
    pub reason: u32,
    pub validity_expiration: u64,
}

const _: () = assert!(core::mem::size_of::<LicensingStatus>() == 40);

/// The status every installed SKU reports (see the crate doc).
pub fn status_of(sku: Guid) -> LicensingStatus {
    LicensingStatus {
        sku,
        status: store::SL_LICENSING_STATUS_UNLICENSED,
        grace_minutes: 0,
        total_grace_days: 0,
        reason: hr::SL_E_RIGHT_NOT_GRANTED,
        validity_expiration: 0,
    }
}

/// SLGetServiceInformation's answer for `name` on an OS of version `ver` (major, minor, build):
/// - "Version" is the licensing service's version, which on Windows is the OS build
///   ("10.0.19041.0" form);
/// - "ActivePlugins" is the full path of `plugin`, the DLL that is answering: nothing else answers
///   licence questions here. Without a path the value is not found, never empty or made up. It only
///   names a file; every product stays unlicensed whether or not a program asks for it;
/// - every other value (the KMS host counters, a host's DNS name, ...) describes an activation
///   service that does not exist here, so it is not found.
pub fn service_value(name: &str, ver: (u32, u32, u32), plugin: Option<&str>) -> Option<String> {
    if name.eq_ignore_ascii_case("Version") {
        return Some(format!("{}.{}.{}.0", ver.0, ver.1, ver.2));
    }
    if name.eq_ignore_ascii_case(ACTIVE_PLUGINS) {
        return plugin
            .filter(|p| !p.is_empty() && !p.contains('\0'))
            .map(String::from);
    }
    None
}

const ACTIVE_PLUGINS: &str = "ActivePlugins";

/// SLDATATYPE (slpublic.h): each type has the number of its registry type.
pub const SL_DATA_SZ: u32 = 1;
pub const SL_DATA_MULTI_SZ: u32 = 7;

/// [`service_value`] as the caller gets it: the SLDATATYPE and the characters with their
/// terminators. "ActivePlugins" is a list of strings, each ended by a NUL and the list by one more;
/// every other value is one NUL-terminated string.
pub fn service_data(
    name: &str,
    ver: (u32, u32, u32),
    plugin: Option<&str>,
) -> Option<(u32, Vec<u16>)> {
    let mut w: Vec<u16> = service_value(name, ver, plugin)?.encode_utf16().collect();
    w.push(0);
    if name.eq_ignore_ascii_case(ACTIVE_PLUGINS) {
        w.push(0);
        return Some((SL_DATA_MULTI_SZ, w));
    }
    Some((SL_DATA_SZ, w))
}

/// Live SLC handles: small integers from a counter (never pointers), so a stale or forged handle
/// is E_INVALIDARG, never a dereference.
pub mod handles {
    use std::sync::Mutex;

    static LIVE: Mutex<(usize, Vec<usize>)> = Mutex::new((0, Vec::new()));
    /// Open handles per process (a leak bound, not a Windows limit).
    pub const MAX_OPEN: usize = 4096;

    fn lock() -> std::sync::MutexGuard<'static, (usize, Vec<usize>)> {
        LIVE.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn open() -> Option<usize> {
        let mut g = lock();
        if g.1.len() >= MAX_OPEN {
            return None;
        }
        g.0 = g.0.wrapping_add(1);
        let h = 0x5c10_0000usize.wrapping_add(g.0 << 4);
        g.1.push(h);
        Some(h)
    }

    pub fn valid(h: usize) -> bool {
        lock().1.contains(&h)
    }

    pub fn close(h: usize) -> bool {
        let mut g = lock();
        match g.1.iter().position(|&x| x == h) {
            Some(i) => {
                g.1.swap_remove(i);
                true
            }
            None => false,
        }
    }
}

#[cfg(windows)]
vmmate_modrt::exports! {
    module SPPC = "sppc";
    fn SLOpen(h: *mut usize) -> u32 => imp::open;
    fn SLClose(h: usize) -> u32 => imp::close;
    fn SLInstallLicense(h: usize, cb: u32, blob: *const u8, id: *mut Guid) -> u32 => imp::install_license;
    fn SLUninstallLicense(h: usize, id: *const Guid) -> u32 => imp::uninstall_license;
    fn SLInstallProofOfPurchase(h: usize, alg: *const u16, key: *const u16, cb: u32, data: *const u8, id: *mut Guid) -> u32
        => imp::install_pkey;
    fn SLUninstallProofOfPurchase(h: usize, id: *const Guid) -> u32 => imp::uninstall_pkey;
    fn SLGetSLIDList(h: usize, q: u32, qid: *const Guid, r: u32, n: *mut u32, out: *mut *mut Guid) -> u32
        => imp::slid_list;
    fn SLGetLicenseInformation(h: usize, id: *const Guid, name: *const u16, ty: *mut u32, cb: *mut u32, out: *mut *mut u8) -> u32
        => imp::license_info;
    fn SLGetPKeyInformation(h: usize, id: *const Guid, name: *const u16, ty: *mut u32, cb: *mut u32, out: *mut *mut u8) -> u32
        => imp::pkey_info;
    fn SLGetInstalledProductKeyIds(h: usize, sku: *const Guid, n: *mut u32, out: *mut *mut Guid) -> u32
        => imp::installed_pkeys;
    fn SLGetLicensingStatusInformation(h: usize, app: *const Guid, sku: *const Guid, right: *const u16, n: *mut u32, out: *mut *mut LicensingStatus) -> u32
        => imp::status;
    fn SLConsumeRight(h: usize, app: *const Guid, sku: *const Guid, right: *const u16, reserved: *mut core::ffi::c_void) -> u32
        => imp::consume;
    fn SLGetPolicyInformationDWORD(h: usize, name: *const u16, v: *mut u32) -> u32 => imp::policy_dword;
    fn SLGetPolicyInformation(h: usize, name: *const u16, ty: *mut u32, cb: *mut u32, out: *mut *mut u8) -> u32
        => imp::policy_info;
    fn SLLoadApplicationPolicies(app: *const Guid, sku: *const Guid, flags: u32, out: *mut usize) -> u32
        => imp::load_app_policies;
    fn SLGetApplicationPolicy(p: usize, name: *const u16, ty: *mut u32, cb: *mut u32, out: *mut *mut u8) -> u32
        => imp::app_policy;
    fn SLUnloadApplicationPolicies(p: usize, flags: u32) -> u32 => imp::unload_app_policies;
    fn SLSetAuthenticationData(h: usize, cb: u32, data: *const u8) -> u32 => imp::set_authentication_data;
    fn SLGetServiceInformation(h: usize, name: *const u16, ty: *mut u32, cb: *mut u32, out: *mut *mut u8) -> u32
        => imp::service_info;
    fn SLGetProductSkuInformation(h: usize, sku: *const Guid, name: *const u16, ty: *mut u32, cb: *mut u32, out: *mut *mut u8) -> u32
        => imp::sku_info;
    fn SLGetAuthenticationResult(h: usize, cb: *mut u32, out: *mut *mut u8) -> u32 => imp::authentication_result;
}

#[cfg(windows)]
mod imp {
    use super::{Guid, LicensingStatus, SL_DATA_SZ, handles, hr, service_data, status_of, store};
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GetCurrentThreadId() -> u32;
        fn GetTickCount64() -> u64;
        fn GetModuleHandleExW(flags: u32, addr: *const u16, m: *mut *mut c_void) -> i32;
        fn GetModuleFileNameW(m: *mut c_void, name: *mut u16, n: u32) -> u32;
        fn RtlCaptureStackBackTrace(
            skip: u32,
            n: u32,
            frames: *mut *mut c_void,
            hash: *mut u32,
        ) -> u16;
    }

    /// RTL_OSVERSIONINFOW (only the fields read).
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        csd: [u16; 128],
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
    }

    /// Longest wide-string argument read, in characters.
    const MAX_WSTR: usize = 32767;

    fn store() -> store::Store {
        let base = std::env::var_os("ProgramData")
            .filter(|v| !v.is_empty())
            .map_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"), Into::into);
        store::Store::new(base.join("vmmate").join("spp"))
    }

    fn trace(s: &store::Store, line: impl FnOnce() -> String) {
        let dir = s.dir();
        let on = std::env::var_os("VMMATE_SPPC_TRACE").is_some_and(|v| v == "1");
        if !on && !dir.join("trace.on").is_file() {
            return;
        }
        // pid, thread, ms since boot, the line, then the callers (module+offset) so a call can be
        // matched to the code that acts on its result (diagnostics only). Built before LOG is
        // taken: GetModuleHandleExW takes the loader lock, and an SL call from a DllMain on
        // another thread would otherwise wait on LOG while holding it.
        // SAFETY: plain Win32 queries.
        let (tid, ms) = unsafe { (GetCurrentThreadId(), GetTickCount64()) };
        let l = format!(
            "{} {tid} {ms} {} <- {}\n",
            std::process::id(),
            line(),
            callers()
        );
        // one file per process, created exclusively (a planted link is removed, not followed)
        static LOG: std::sync::Mutex<Option<(std::fs::File, u64)>> = std::sync::Mutex::new(None);
        let mut g = LOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.is_none() {
            // keep the newest 32 logs, 32 MiB in all (a log is at most 1 MiB)
            store::prune_traces(dir, 31, 31 << 20);
            let log = dir.join(format!("trace-{}.log", std::process::id()));
            match store::create_exclusive(&log) {
                Ok(f) => *g = Some((f, 0)),
                Err(_) => return,
            }
        }
        use std::io::Write;
        if let Some((f, n)) = g.as_mut()
            && *n < (1 << 20)
        {
            *n += l.len() as u64;
            let _ = f.write_all(l.as_bytes());
        }
    }

    /// Up to 12 return addresses above the export, as `module+0xoffset` (trace only).
    fn callers() -> String {
        let mut frames = [core::ptr::null_mut::<c_void>(); 12];
        // SAFETY: a buffer of 12 slots; skips this function and trace().
        let n =
            unsafe { RtlCaptureStackBackTrace(2, 12, frames.as_mut_ptr(), core::ptr::null_mut()) };
        let mut out = String::new();
        for &pc in frames.iter().take(usize::from(n).min(12)) {
            let mut m: *mut c_void = core::ptr::null_mut();
            let mut name = [0u16; 260];
            // SAFETY: FROM_ADDRESS | UNCHANGED_REFCOUNT; a 260-character buffer.
            let len = unsafe {
                if GetModuleHandleExW(0x6, pc.cast(), &mut m) == 0 {
                    0
                } else {
                    GetModuleFileNameW(m, name.as_mut_ptr(), 260)
                }
            } as usize;
            let full = String::from_utf16_lossy(&name[..len.min(260)]);
            let short = full.rsplit('\\').next().unwrap_or("?");
            if !out.is_empty() {
                out.push(' ');
            }
            if len == 0 {
                out.push_str(&format!("{:#x}", pc as usize));
            } else {
                out.push_str(&format!("{short}+{:#x}", pc as usize - m as usize));
            }
        }
        out
    }

    /// A NUL-terminated wide string (bounded), or None for NULL / too long.
    unsafe fn wstr(p: *const u16) -> Option<String> {
        if p.is_null() {
            return None;
        }
        let mut n = 0;
        // SAFETY: the caller's NUL-terminated string, read up to MAX_WSTR characters.
        while unsafe { p.add(n).read_unaligned() } != 0 {
            n += 1;
            if n > MAX_WSTR {
                return None;
            }
        }
        // SAFETY: n characters checked above.
        Some(String::from_utf16_lossy(unsafe {
            core::slice::from_raw_parts(p, n)
        }))
    }

    unsafe fn guid_in(p: *const Guid) -> Option<Guid> {
        // SAFETY: the caller's SLID or NULL.
        (!p.is_null()).then(|| unsafe { p.read_unaligned() })
    }

    /// `items` in a LocalAlloc block (at least one byte, so a zero count still gets a pointer
    /// the caller may LocalFree).
    unsafe fn alloc_copy<T: Copy>(items: &[T]) -> Option<*mut T> {
        let bytes = core::mem::size_of_val(items).max(1);
        // SAFETY: LMEM_FIXED | LMEM_ZEROINIT.
        let p = unsafe { LocalAlloc(0x40, bytes) }.cast::<T>();
        if p.is_null() {
            return None;
        }
        // SAFETY: a fresh block of size_of_val(items) bytes.
        unsafe { core::ptr::copy_nonoverlapping(items.as_ptr(), p, items.len()) };
        Some(p)
    }

    unsafe fn out_list(n: *mut u32, out: *mut *mut Guid, ids: &[Guid]) -> u32 {
        // SAFETY: the caller's checked out pointers.
        unsafe {
            let Some(p) = alloc_copy(ids) else {
                return hr::E_OUTOFMEMORY;
            };
            n.write_unaligned(ids.len() as u32);
            out.write_unaligned(p);
        }
        hr::S_OK
    }

    unsafe fn out_sz(ty: *mut u32, cb: *mut u32, out: *mut *mut u8, v: &str) -> u32 {
        let mut w: Vec<u16> = v.encode_utf16().collect();
        w.push(0);
        // SAFETY: the caller's checked out pointers.
        unsafe { out_wide(ty, cb, out, SL_DATA_SZ, &w) }
    }

    /// `w` (its terminators included) as a value of type `data_type`.
    unsafe fn out_wide(
        ty: *mut u32,
        cb: *mut u32,
        out: *mut *mut u8,
        data_type: u32,
        w: &[u16],
    ) -> u32 {
        // SAFETY: the caller's checked out pointers.
        unsafe {
            let Some(p) = alloc_copy(w) else {
                return hr::E_OUTOFMEMORY;
            };
            if !ty.is_null() {
                ty.write_unaligned(data_type);
            }
            cb.write_unaligned((w.len() * 2) as u32);
            out.write_unaligned(p.cast());
        }
        hr::S_OK
    }

    pub unsafe fn open(h: *mut usize) -> Option<u32> {
        if h.is_null() {
            return Some(hr::E_INVALIDARG);
        }
        let Some(v) = handles::open() else {
            return Some(hr::E_OUTOFMEMORY);
        };
        // SAFETY: non-NULL out pointer.
        unsafe { h.write_unaligned(v) };
        trace(&store(), || format!("SLOpen -> {v:#x}"));
        Some(hr::S_OK)
    }

    pub unsafe fn close(h: usize) -> Option<u32> {
        Some(if handles::close(h) {
            hr::S_OK
        } else {
            hr::E_INVALIDARG
        })
    }

    pub unsafe fn install_license(
        h: usize,
        cb: u32,
        blob: *const u8,
        id: *mut Guid,
    ) -> Option<u32> {
        if !handles::valid(h) || blob.is_null() || id.is_null() || cb == 0 {
            return Some(hr::E_INVALIDARG);
        }
        if cb as usize > store::MAX_BLOB {
            return Some(hr::SL_E_INVALID_LICENSE);
        }
        // SAFETY: the caller's blob of cb bytes.
        let b = unsafe { core::slice::from_raw_parts(blob, cb as usize) };
        let s = store();
        let r = s.install_license(b);
        trace(&s, || format!("SLInstallLicense {cb} bytes -> {r:x?}"));
        Some(match r {
            Ok(g) => {
                // SAFETY: non-NULL out pointer.
                unsafe { id.write_unaligned(g) };
                hr::S_OK
            }
            Err(e) => e,
        })
    }

    pub unsafe fn uninstall_license(h: usize, id: *const Guid) -> Option<u32> {
        // SAFETY: the caller's SLID.
        let (true, Some(g)) = (handles::valid(h), unsafe { guid_in(id) }) else {
            return Some(hr::E_INVALIDARG);
        };
        let s = store();
        let r = s.uninstall_license(&g);
        trace(&s, || {
            format!("SLUninstallLicense {} -> {r:x?}", g.braced())
        });
        Some(r.err().unwrap_or(hr::S_OK))
    }

    pub unsafe fn install_pkey(
        h: usize,
        alg: *const u16,
        key: *const u16,
        _cb: u32,
        _data: *const u8,
        id: *mut Guid,
    ) -> Option<u32> {
        // SAFETY: the caller's strings.
        let (alg, key) = unsafe { (wstr(alg), wstr(key)) };
        let (true, Some(alg), Some(key), false) = (handles::valid(h), alg, key, id.is_null())
        else {
            return Some(hr::E_INVALIDARG);
        };
        let s = store();
        let r = s.install_pkey(&alg, &key);
        trace(&s, || {
            format!("SLInstallProofOfPurchase alg={alg} -> {r:x?}")
        });
        Some(match r {
            Ok(g) => {
                // SAFETY: non-NULL out pointer.
                unsafe { id.write_unaligned(g) };
                hr::S_OK
            }
            Err(e) => e,
        })
    }

    pub unsafe fn uninstall_pkey(h: usize, id: *const Guid) -> Option<u32> {
        // SAFETY: the caller's SLID.
        let (true, Some(g)) = (handles::valid(h), unsafe { guid_in(id) }) else {
            return Some(hr::E_INVALIDARG);
        };
        let s = store();
        let r = s.uninstall_pkey(&g);
        trace(&s, || {
            format!("SLUninstallProofOfPurchase {} -> {r:x?}", g.braced())
        });
        Some(r.err().unwrap_or(hr::S_OK))
    }

    pub unsafe fn slid_list(
        h: usize,
        q: u32,
        qid: *const Guid,
        r: u32,
        n: *mut u32,
        out: *mut *mut Guid,
    ) -> Option<u32> {
        let (true, Some(qt), Some(rt), false, false) = (
            handles::valid(h),
            store::IdType::from_raw(q),
            store::IdType::from_raw(r),
            n.is_null(),
            out.is_null(),
        ) else {
            return Some(hr::E_INVALIDARG);
        };
        // SAFETY: the caller's SLID or NULL.
        let qg = unsafe { guid_in(qid) };
        let s = store();
        let res = s.snapshot().slid_list(qt, qg.as_ref(), rt);
        trace(&s, || {
            format!(
                "SLGetSLIDList {qt:?} {} {rt:?} -> {}",
                qg.map_or("NULL".into(), |g| g.braced()),
                match &res {
                    Ok(v) => format!("{} ids", v.len()),
                    Err(e) => format!("{e:#x}"),
                }
            )
        });
        Some(match res {
            // SAFETY: checked out pointers.
            Ok(v) => unsafe { out_list(n, out, &v) },
            Err(e) => e,
        })
    }

    pub unsafe fn license_info(
        h: usize,
        id: *const Guid,
        name: *const u16,
        ty: *mut u32,
        cb: *mut u32,
        out: *mut *mut u8,
    ) -> Option<u32> {
        // SAFETY: the caller's arguments.
        let (g, nm) = unsafe { (guid_in(id), wstr(name)) };
        let (true, Some(g), Some(nm), false, false) =
            (handles::valid(h), g, nm, cb.is_null(), out.is_null())
        else {
            return Some(hr::E_INVALIDARG);
        };
        let s = store();
        let r = s.snapshot().license_info(&g, &nm);
        trace(&s, || {
            format!("SLGetLicenseInformation {} {nm} -> {r:x?}", g.braced())
        });
        Some(match r {
            // SAFETY: checked out pointers.
            Ok(v) => unsafe { out_sz(ty, cb, out, &v) },
            Err(e) => e,
        })
    }

    pub unsafe fn pkey_info(
        h: usize,
        id: *const Guid,
        name: *const u16,
        ty: *mut u32,
        cb: *mut u32,
        out: *mut *mut u8,
    ) -> Option<u32> {
        // SAFETY: the caller's arguments.
        let (g, nm) = unsafe { (guid_in(id), wstr(name)) };
        let (true, Some(g), Some(nm), false, false) =
            (handles::valid(h), g, nm, cb.is_null(), out.is_null())
        else {
            return Some(hr::E_INVALIDARG);
        };
        let s = store();
        let r = s.pkey_info(&g, &nm);
        trace(&s, || {
            format!(
                "SLGetPKeyInformation {} {nm} -> {}",
                g.braced(),
                r.as_ref()
                    .map_or_else(|e| format!("{e:#x}"), |_| "ok".into())
            )
        });
        Some(match r {
            // SAFETY: checked out pointers.
            Ok(v) => unsafe { out_sz(ty, cb, out, &v) },
            Err(e) => e,
        })
    }

    pub unsafe fn installed_pkeys(
        h: usize,
        sku: *const Guid,
        n: *mut u32,
        out: *mut *mut Guid,
    ) -> Option<u32> {
        if !handles::valid(h) || sku.is_null() || n.is_null() || out.is_null() {
            return Some(hr::E_INVALIDARG);
        }
        let s = store();
        // SAFETY: non-NULL SLID.
        let g = unsafe { sku.read_unaligned() };
        // recorded keys are never decoded, so none is bound to a SKU
        let r = if s.snapshot().skus(None, Some(&g)).is_empty() {
            hr::SL_E_PRODUCT_SKU_NOT_INSTALLED
        } else {
            hr::SL_E_PKEY_NOT_INSTALLED
        };
        trace(&s, || {
            format!("SLGetInstalledProductKeyIds {} -> {r:#x}", g.braced())
        });
        Some(r)
    }

    pub unsafe fn status(
        h: usize,
        app: *const Guid,
        sku: *const Guid,
        right: *const u16,
        n: *mut u32,
        out: *mut *mut LicensingStatus,
    ) -> Option<u32> {
        if !handles::valid(h) || n.is_null() || out.is_null() {
            return Some(hr::E_INVALIDARG);
        }
        // SAFETY: the caller's SLIDs or NULL; the right name is only traced.
        let (a, k, rn) = unsafe { (guid_in(app), guid_in(sku), wstr(right)) };
        let s = store();
        let v: Vec<LicensingStatus> = s
            .snapshot()
            .skus(a.as_ref(), k.as_ref())
            .into_iter()
            .map(status_of)
            .collect();
        trace(&s, || {
            format!(
                "SLGetLicensingStatusInformation {:?} {:?} {rn:?} -> {} unlicensed",
                a.map(|g| g.braced()),
                k.map(|g| g.braced()),
                v.len()
            )
        });
        // SAFETY: checked out pointers.
        unsafe {
            let Some(p) = alloc_copy(&v) else {
                return Some(hr::E_OUTOFMEMORY);
            };
            n.write_unaligned(v.len() as u32);
            out.write_unaligned(p);
        }
        Some(hr::S_OK)
    }

    pub unsafe fn consume(
        h: usize,
        app: *const Guid,
        sku: *const Guid,
        right: *const u16,
        _reserved: *mut c_void,
    ) -> Option<u32> {
        // SAFETY: the caller's SLIDs; the right name is only traced.
        let (a, k, rn) = unsafe { (guid_in(app), guid_in(sku), wstr(right)) };
        let (true, Some(a)) = (handles::valid(h), a) else {
            return Some(hr::E_INVALIDARG);
        };
        let s = store();
        let r = s.snapshot().consume_right(&a, k.as_ref());
        trace(&s, || {
            format!(
                "SLConsumeRight {} {:?} {rn:?} -> {r:#x}",
                a.braced(),
                k.map(|g| g.braced())
            )
        });
        Some(r)
    }

    pub unsafe fn policy_dword(h: usize, name: *const u16, v: *mut u32) -> Option<u32> {
        // SAFETY: the caller's string.
        let nm = unsafe { wstr(name) };
        let (true, Some(nm), false) = (handles::valid(h), nm, v.is_null()) else {
            return Some(hr::E_INVALIDARG);
        };
        // policies come from consumed rights; none is ever consumed
        let s = store();
        trace(&s, || {
            format!("SLGetPolicyInformationDWORD {nm} -> SL_E_RIGHT_NOT_CONSUMED")
        });
        Some(hr::SL_E_RIGHT_NOT_CONSUMED)
    }

    /// SLGetPolicyInformation: like the DWORD form, a policy value exists only after a right was
    /// consumed, and none ever is (no licence is activated here).
    pub unsafe fn policy_info(
        h: usize,
        name: *const u16,
        ty: *mut u32,
        cb: *mut u32,
        out: *mut *mut u8,
    ) -> Option<u32> {
        // SAFETY: the caller's string.
        let nm = unsafe { wstr(name) };
        let (true, Some(nm)) = (handles::valid(h), nm) else {
            return Some(hr::E_INVALIDARG);
        };
        if ty.is_null() || cb.is_null() || out.is_null() {
            return Some(hr::E_INVALIDARG);
        }
        // SAFETY: non-NULL out pointers of the caller; cleared so no stale value is read.
        unsafe {
            out.write_unaligned(core::ptr::null_mut());
            cb.write_unaligned(0);
        }
        let s = store();
        trace(&s, || {
            format!("SLGetPolicyInformation {nm} -> SL_E_RIGHT_NOT_CONSUMED")
        });
        Some(hr::SL_E_RIGHT_NOT_CONSUMED)
    }

    /// SLLoadApplicationPolicies: the policies of an application come from a right consumed for
    /// it; none is consumed, so no policy context is handed out (`*out` = NULL).
    pub unsafe fn load_app_policies(
        app: *const Guid,
        sku: *const Guid,
        flags: u32,
        out: *mut usize,
    ) -> Option<u32> {
        if out.is_null() {
            return Some(hr::E_INVALIDARG);
        }
        // SAFETY: non-NULL out pointer of the caller.
        unsafe { out.write_unaligned(0) };
        // SAFETY: the caller's SLIDs or NULL.
        let (a, k) = unsafe { (guid_in(app), guid_in(sku)) };
        let Some(a) = a else {
            return Some(hr::E_INVALIDARG);
        };
        let s = store();
        trace(&s, || {
            format!(
                "SLLoadApplicationPolicies {} {:?} {flags:#x} -> SL_E_RIGHT_NOT_CONSUMED",
                a.braced(),
                k.map(|g| g.braced())
            )
        });
        Some(hr::SL_E_RIGHT_NOT_CONSUMED)
    }

    /// No policy context is ever issued, so every context is invalid.
    pub unsafe fn app_policy(
        p: usize,
        name: *const u16,
        _ty: *mut u32,
        cb: *mut u32,
        out: *mut *mut u8,
    ) -> Option<u32> {
        if !out.is_null() {
            // SAFETY: non-NULL out pointer of the caller.
            unsafe { out.write_unaligned(core::ptr::null_mut()) };
        }
        if !cb.is_null() {
            // SAFETY: as above.
            unsafe { cb.write_unaligned(0) };
        }
        // SAFETY: the caller's string, only traced.
        let nm = unsafe { wstr(name) };
        let s = store();
        trace(&s, || {
            format!("SLGetApplicationPolicy {p:#x} {nm:?} -> E_INVALIDARG")
        });
        Some(hr::E_INVALIDARG)
    }

    pub unsafe fn unload_app_policies(p: usize, _flags: u32) -> Option<u32> {
        let s = store();
        trace(&s, || {
            format!("SLUnloadApplicationPolicies {p:#x} -> E_INVALIDARG")
        });
        Some(hr::E_INVALIDARG)
    }

    /// SLSetAuthenticationData: the session's authentication blob is accepted and not kept. Nothing
    /// in this store ever authenticates a caller or produces an authentication result, so the data
    /// has no effect on any licensing answer. An invalid handle, or a NULL blob with a size, is
    /// E_INVALIDARG.
    pub unsafe fn set_authentication_data(h: usize, cb: u32, data: *const u8) -> Option<u32> {
        let r = if !handles::valid(h) || (cb != 0 && data.is_null()) {
            hr::E_INVALIDARG
        } else {
            hr::S_OK
        };
        let s = store();
        trace(&s, || {
            format!("SLSetAuthenticationData {h:#x} {cb} bytes -> {r:#010x}")
        });
        Some(r)
    }

    /// The full Windows path of the module this code runs in, or None when Windows doesn't give it.
    fn own_module_path() -> Option<String> {
        /// Longest path Windows gives, in characters, with its NUL.
        const MAX_PATH_CHARS: usize = 32768;
        let mut m: *mut c_void = core::ptr::null_mut();
        let here = own_module_path as *const () as *const u16;
        // SAFETY: FROM_ADDRESS | UNCHANGED_REFCOUNT with an address inside this module.
        if unsafe { GetModuleHandleExW(0x6, here, &mut m) } == 0 {
            return None;
        }
        let mut name = vec![0u16; 260];
        loop {
            // SAFETY: a buffer of name.len() characters.
            let n = unsafe { GetModuleFileNameW(m, name.as_mut_ptr(), name.len() as u32) } as usize;
            if n == 0 {
                return None;
            }
            // a path that doesn't fit is cut and fills the buffer
            if n < name.len() {
                return String::from_utf16(&name[..n]).ok();
            }
            if name.len() >= MAX_PATH_CHARS {
                return None;
            }
            name.resize((name.len() * 2).min(MAX_PATH_CHARS), 0);
        }
    }

    /// SLGetServiceInformation: "Version" is the OS version the process sees (RtlGetVersion, so
    /// it agrees with what the app reads elsewhere); "ActivePlugins" is this DLL's own path; other
    /// values: SL_E_VALUE_NOT_FOUND (`service_value`).
    pub unsafe fn service_info(
        h: usize,
        name: *const u16,
        ty: *mut u32,
        cb: *mut u32,
        out: *mut *mut u8,
    ) -> Option<u32> {
        // SAFETY: the caller's string.
        let nm = unsafe { wstr(name) };
        let (true, Some(nm)) = (handles::valid(h), nm) else {
            return Some(hr::E_INVALIDARG);
        };
        if cb.is_null() || out.is_null() {
            return Some(hr::E_INVALIDARG);
        }
        // SAFETY: non-NULL out pointers of the caller; cleared so no stale value is read.
        unsafe {
            out.write_unaligned(core::ptr::null_mut());
            cb.write_unaligned(0);
        }
        let mut v = OsVersionInfo {
            size: core::mem::size_of::<OsVersionInfo>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform: 0,
            csd: [0; 128],
        };
        // SAFETY: a sized RTL_OSVERSIONINFOW; RtlGetVersion always succeeds for it.
        unsafe { RtlGetVersion(&mut v) };
        let plugin = own_module_path();
        let r = match service_data(&nm, (v.major, v.minor, v.build), plugin.as_deref()) {
            // SAFETY: the out pointers checked above (ty may be NULL).
            Some((t, w)) => unsafe { out_wide(ty, cb, out, t, &w) },
            None => hr::SL_E_VALUE_NOT_FOUND,
        };
        let s = store();
        trace(&s, || format!("SLGetServiceInformation {nm} -> {r:#010x}"));
        Some(r)
    }

    pub unsafe fn sku_info(
        h: usize,
        sku: *const Guid,
        name: *const u16,
        ty: *mut u32,
        cb: *mut u32,
        out: *mut *mut u8,
    ) -> Option<u32> {
        // SAFETY: the caller's arguments.
        let (g, nm) = unsafe { (guid_in(sku), wstr(name)) };
        let (true, Some(g), Some(nm), false, false) =
            (handles::valid(h), g, nm, cb.is_null(), out.is_null())
        else {
            return Some(hr::E_INVALIDARG);
        };
        // SAFETY: non-NULL out pointers of the caller; cleared so no stale value is read on an error.
        unsafe {
            out.write_unaligned(core::ptr::null_mut());
            cb.write_unaligned(0);
        }
        let s = store();
        let r = s.snapshot().sku_info(&g, &nm);
        trace(&s, || {
            format!("SLGetProductSkuInformation {} {nm} -> {r:x?}", g.braced())
        });
        Some(match r {
            // SAFETY: checked out pointers.
            Ok(v) => unsafe { out_sz(ty, cb, out, &v) },
            Err(e) => e,
        })
    }

    /// SLGetAuthenticationResult: nothing here authenticates the data SLSetAuthenticationData
    /// accepted, so there is no result to hand out: SL_E_NOT_SUPPORTED, out cleared. Never a
    /// made-up "authenticated" answer.
    pub unsafe fn authentication_result(h: usize, cb: *mut u32, out: *mut *mut u8) -> Option<u32> {
        if !out.is_null() {
            // SAFETY: non-NULL out pointer of the caller.
            unsafe { out.write_unaligned(core::ptr::null_mut()) };
        }
        if !cb.is_null() {
            // SAFETY: as above.
            unsafe { cb.write_unaligned(0) };
        }
        let r = if handles::valid(h) {
            hr::SL_E_NOT_SUPPORTED
        } else {
            hr::E_INVALIDARG
        };
        let s = store();
        trace(&s, || {
            format!("SLGetAuthenticationResult {h:#x} -> {r:#010x}")
        });
        Some(r)
    }
}
