//! The one GPU identity every VMMate graphics path reports (DXGI adapter descriptions and
//! the D3D10/11 UMD version, D3D9's adapter identifier, DirectDraw's device identifier).
//!
//! Games compare what DXGI says with what the system says: Unreal reads the display class key
//! (`DriverDesc`, `DriverVersion`, `DriverDate`) for the adapter whose description matches,
//! others read WMI's Win32_VideoController (the same key), SetupAPI or D3DKMT (win32u's GPU
//! list). win32u fills all of those from one place, the GPU it lists at boot: on VMMate that is
//! the Mac's GPU as Metal and MoltenVK describe it (vendor 0x106b, MoltenVK's
//! device id, the Metal device's name, e.g. "Apple M2 Pro"), so it follows the chip at run time
//! (M1 to M6) with nothing hard-coded. Before this, VMMate's DXGI answered a fixed device 1,
//! "vmmate GPU (Apple Silicon)" and a UMD version of 1.0.0.0, and D3D9 9.18.0.13: a description
//! no registry key matched and driver versions from 2006, the inputs of "driver out of date" and
//! "GPU not supported" checks (user-complaints pass 4, N1).
//!
//! So this module reads the identity win32u wrote, once per process:
//! - `HKLM\SOFTWARE\Microsoft\DirectX\{adapter}`: VendorId, DeviceId, SubSysId, RevId,
//!   Description (dxdiag's and DXGI's own source on Windows);
//! - the driver version reported as the UMD / D3D9 / DirectDraw version: the DirectX key's
//!   REG_QWORD DriverVersion (what dxdiag and Windows' DXGI read; Wine writes 35.0.15.8180), else
//!   the display class key `...\Control\Class\{4d36e968-...}\0000` DriverVersion string (what WMI,
//!   SetupAPI and Unreal read; Wine writes 35.0.10.1000 with today's DriverDate). Both are 2025
//!   Windows 11 WDDM 3.x numbers, so no age check fires.
//!
//! The vendor stays Apple's (honest): no title sees an AMD or NVIDIA id and then looks for a
//! driver that is not there (nvapi, atiadlxx and amd_ags are not shipped). Anything missing
//! falls back to [`Ident::fallback`].

/// Apple's PCI vendor id (what MoltenVK and win32u report).
pub const VENDOR_APPLE: u32 = 0x106b;
/// NVIDIA's, which DXGI reports only while the NGX front end serves (com/nvapi.rs).
pub const VENDOR_NVIDIA: u32 = 0x10de;

/// Where the NGX core key points (the directory holding our `_nvngx.dll` forwarder).
pub const NGX_CORE_DIR: &str = r"C:\Windows\System32";

/// `HKLM\SOFTWARE\NVIDIA Corporation\Global\NGXCore` `FullPath`, where a DLSS game's SDK finds
/// `_nvngx.dll`: written (volatile: never saved to the hive) while the NGX front end serves
/// (`on`), and ours removed otherwise only when `C:\windows\system32\_nvngx.dll` is absent (see
/// [`ngx_core_may_delete`]), so a second non-served game in the same environment does not delete
/// the key out from under a running served game (while keeping its own DXGI vendor and calls
/// real). A key whose FullPath is not ours is never touched.
#[cfg(windows)]
pub fn sync_ngx_core(on: bool) {
    reg::sync_ngx_core(on);
}

#[cfg(not(windows))]
pub fn sync_ngx_core(_on: bool) {}

/// `NtQueryAttributesFile`: the file name does not exist.
pub const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xc000_0034_u32 as i32;
/// `NtQueryAttributesFile`: a directory component of the path does not exist.
pub const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xc000_003a_u32 as i32;

/// Whether `sync_ngx_core(false)` may delete our `NGXCore` key given the `NTSTATUS` from querying
/// `\??\C:\windows\system32\_nvngx.dll`.
///
/// The controller's `sync_upscalers` removes our `_nvngx.dll` from `system32` only when the
/// environment is idle, so its presence means another served game may still be running in the same
/// environment and needs the key. Only an explicit not-found status
/// ([`STATUS_OBJECT_NAME_NOT_FOUND`] or [`STATUS_OBJECT_PATH_NOT_FOUND`]) allows deletion; success
/// (`>= 0`) or any other error keeps the key. The non-served process's own vendor and nvapi calls
/// stay real regardless (`VMMATE_UPSCALE_NGX=0`).
pub fn ngx_core_may_delete(nvngx_query_status: i32) -> bool {
    matches!(
        nvngx_query_status,
        STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND
    )
}

/// The driver version win32u writes for a vendor other than AMD, Intel and NVIDIA
/// (`driver_vendor_to_version`).
pub const DEFAULT_DRIVER: &str = "35.0.10.1000";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    pub vendor: u32,
    pub device: u32,
    pub subsys: u32,
    pub revision: u32,
    /// What DXGI's Description and D3D9's Description carry.
    pub name: String,
    /// `a.b.c.d` packed 16 bits each (LARGE_INTEGER: HighPart a.b, LowPart c.d).
    pub driver_version: u64,
}

impl Ident {
    /// No registry answer: Apple, device 1 (unknown), a generic name, the default version.
    pub fn fallback() -> Ident {
        Ident {
            vendor: VENDOR_APPLE,
            device: 1,
            subsys: 0,
            revision: 0,
            name: "Apple GPU".into(),
            driver_version: parse_driver_version(DEFAULT_DRIVER).unwrap_or(0),
        }
    }

    /// Builds the identity from what the registry held (each part optional).
    pub fn from_parts(
        vendor: Option<u32>,
        device: Option<u32>,
        subsys: Option<u32>,
        revision: Option<u32>,
        name: Option<&str>,
        driver_qword: Option<u64>,
        driver: Option<&str>,
    ) -> Ident {
        let f = Ident::fallback();
        let name = name
            .map(|n| n.trim())
            .filter(|n| !n.is_empty() && n.len() <= 127)
            .map_or(f.name.clone(), str::to_string);
        Ident {
            vendor: vendor.filter(|&v| v != 0).unwrap_or(f.vendor),
            device: device.filter(|&d| d != 0).unwrap_or(f.device),
            subsys: subsys.unwrap_or(0),
            revision: revision.unwrap_or(0),
            name,
            // the DirectX key's REG_QWORD first (DXGI's own source and dxdiag's on Windows),
            // then the display class key's string
            driver_version: driver_qword
                .filter(|&v| v != 0)
                .or_else(|| driver.and_then(parse_driver_version))
                .unwrap_or(f.driver_version),
        }
    }

    /// The version as `a.b.c.d`.
    pub fn driver_version_string(&self) -> String {
        let v = self.driver_version;
        format!(
            "{}.{}.{}.{}",
            v >> 48,
            (v >> 32) & 0xffff,
            (v >> 16) & 0xffff,
            v & 0xffff
        )
    }
}

/// `"35.0.10.1000"` -> 35 << 48 | 0 << 32 | 10 << 16 | 1000. Four parts, each below 65536.
pub fn parse_driver_version(s: &str) -> Option<u64> {
    let mut v = 0u64;
    let mut n = 0;
    for p in s.trim().split('.') {
        let x: u16 = p.parse().ok()?;
        v = v << 16 | x as u64;
        n += 1;
    }
    (n == 4).then_some(v)
}

/// The identity of the process: one final answer, and before it at most one provisional one.
///
/// DXGI, D3D9 and DirectDraw must agree within a process (an app that saw "Apple GPU" from D3D9
/// and then the Metal name from DXGI would look for two adapters), so the first answer given
/// outside the loader lock is final for the rest of the process, the fallback included. Such a
/// read first has win32u enumerate the displays (`reg::wake_display_devices`), which writes the
/// volatile DirectX keys if this session has not yet, so there is no later retry.
///
/// Under the loader lock (GetDesc from a DllMain) that enumeration must not run: it reaches
/// win32u's display lock and driver load, i.e. LoadLibrary, and a thread holding the display
/// lock that waits for the loader lock deadlocks with us (ABBA). There the read is
/// registry-only. A registry hit is the same identity a woken read gives, so it is final. A
/// miss hands out the fallback as a *provisional* answer: it is not stored as final, and the
/// first call outside the loader lock reads again (with the wake) and fixes the final answer,
/// so the provisional one is upgraded at most once. The trade-off: a DllMain caller that got
/// the provisional fallback can see a different identity from later calls in the same process.
/// That only happens when the keys did not exist yet, i.e. before this session's first display
/// enumeration, and the alternative (fixing the fallback for life, or a possible deadlock) is
/// worse.
pub struct Cache {
    ident: std::sync::OnceLock<Ident>,
    provisional: std::sync::OnceLock<Ident>,
}

impl Cache {
    pub const fn new() -> Cache {
        Cache {
            ident: std::sync::OnceLock::new(),
            provisional: std::sync::OnceLock::new(),
        }
    }

    /// The identity for a caller; `under_loader_lock` says whether this thread holds the loader
    /// lock. `read(wake)` reads the registry, waking win32u's display devices first when `wake`
    /// is true (never under the loader lock). `read` runs outside any lock (no thread ever waits
    /// for another's read); a race keeps the first stored answer, and every caller gets that one.
    pub fn get(&self, under_loader_lock: bool, read: impl FnOnce(bool) -> Option<Ident>) -> &Ident {
        if let Some(i) = self.ident.get() {
            return i;
        }
        if under_loader_lock {
            if let Some(i) = self.provisional.get() {
                return i;
            }
            return match read(false) {
                Some(i) => {
                    let _ = self.ident.set(i);
                    self.ident
                        .get()
                        .unwrap_or_else(|| unreachable!("set above"))
                }
                None => {
                    let _ = self.provisional.set(Ident::fallback());
                    self.provisional
                        .get()
                        .unwrap_or_else(|| unreachable!("set above"))
                }
            };
        }
        let i = read(true).unwrap_or_else(Ident::fallback);
        let _ = self.ident.set(i);
        self.ident
            .get()
            .unwrap_or_else(|| unreachable!("set above"))
    }
}

/// What the DirectX adapter key held.
#[derive(Debug, Clone, Default)]
pub struct AdapterParts {
    pub vendor: Option<u32>,
    pub device: Option<u32>,
    pub subsys: Option<u32>,
    pub revision: Option<u32>,
    pub name: Option<String>,
    pub driver_qword: Option<u64>,
}

/// The identity from the DirectX adapter key and the display class key's DriverDesc and
/// DriverVersion. None (a failed read, so the fallback) without the adapter key: a class key
/// alone would pair the fallback's vendor and device with a real name and version, an identity
/// no other API reports.
pub fn assemble(
    adapter: Option<AdapterParts>,
    class_name: Option<&str>,
    class_driver: Option<&str>,
) -> Option<Ident> {
    let a = adapter?;
    Some(Ident::from_parts(
        a.vendor,
        a.device,
        a.subsys,
        a.revision,
        a.name.as_deref().or(class_name),
        a.driver_qword,
        class_driver,
    ))
}

/// A registry integer from its little-endian data, zero-extended when shorter than `N` bytes
/// (None when empty; extra bytes ignored). win32u writes the DirectX key's VendorId and DeviceId
/// as REG_DWORD from UINT16 fields (sysparams.c `sizeof(pci->vendor)`), so their data is two
/// bytes; Windows' RegQueryValueEx into a zeroed DWORD reads the same value.
pub fn le_int<const N: usize>(d: &[u8]) -> Option<u64> {
    if d.is_empty() {
        return None;
    }
    let mut b = [0u8; 8];
    let n = d.len().min(N).min(8);
    b[..n].copy_from_slice(&d[..n]);
    Some(u64::from_le_bytes(b))
}

/// NtEnumerateKey's end of the subkey list.
pub const STATUS_NO_MORE_ENTRIES: i32 = 0x8000_001a_u32 as i32;

/// The names of subkeys `0..max`, `at(i)` giving a name or an NTSTATUS. Only
/// STATUS_NO_MORE_ENTRIES ends the list; any other error (e.g. STATUS_BUFFER_OVERFLOW for a
/// long name) skips that index.
pub fn subkey_names(max: u32, mut at: impl FnMut(u32) -> Result<String, i32>) -> Vec<String> {
    let mut v = Vec::new();
    for i in 0..max {
        match at(i) {
            Ok(n) => v.push(n),
            Err(STATUS_NO_MORE_ENTRIES) => break,
            Err(_) => {}
        }
    }
    v
}

impl Default for Cache {
    fn default() -> Cache {
        Cache::new()
    }
}

static CACHE: Cache = Cache::new();

/// The process's identity. The registry is read with ntdll's statically imported Nt*Key calls,
/// with no loader call of ours (GetModuleHandle and GetProcAddress take Wine's loader lock).
/// Outside the loader lock it first runs one statically imported EnumDisplayDevicesW, which can
/// load the display driver (LoadLibrary); a thread that holds the loader lock (GetDesc from a
/// DllMain) skips it and reads the registry only (see [`Cache`]).
#[cfg(windows)]
pub fn get() -> &'static Ident {
    CACHE.get(reg::loader_lock_held(), reg::read)
}

/// A REG_SZ value of the current user's registry key `path` (relative to HKCU), read through
/// ntdll; None when the key or value is missing or not a string.
#[cfg(windows)]
pub fn user_string(path: &str, name: &str) -> Option<String> {
    reg::user_string(path, name)
}

#[cfg(not(windows))]
pub fn get() -> &'static Ident {
    CACHE.get(false, |_| None)
}

/// Writes `s` NUL-terminated into a UTF-16 field, truncated to fit.
pub fn copy_wide(dst: &mut [u16], s: &str) {
    if dst.is_empty() {
        return;
    }
    let last = dst.len() - 1;
    let mut i = 0;
    for c in s.encode_utf16() {
        if i == last {
            break;
        }
        dst[i] = c;
        i += 1;
    }
    dst[i..].fill(0);
}

/// Writes `s` NUL-terminated into an ANSI field (non-ASCII as '?'), truncated to fit.
pub fn copy_ansi(dst: &mut [u8], s: &str) {
    if dst.is_empty() {
        return;
    }
    let last = dst.len() - 1;
    let mut i = 0;
    for c in s.chars() {
        if i == last {
            break;
        }
        dst[i] = if c.is_ascii() && !c.is_ascii_control() {
            c as u8
        } else {
            b'?'
        };
        i += 1;
    }
    dst[i..].fill(0);
}

#[cfg(windows)]
mod reg {
    use super::Ident;
    use std::ffi::c_void;

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        max: u16,
        buf: *const u16,
    }

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root: *mut c_void,
        name: *const UnicodeString,
        attributes: u32,
        sd: *const c_void,
        qos: *const c_void,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtOpenKey(key: *mut *mut c_void, access: u32, attr: *const ObjectAttributes) -> i32;
        fn NtEnumerateKey(
            key: *mut c_void,
            index: u32,
            class: u32,
            info: *mut c_void,
            len: u32,
            ret: *mut u32,
        ) -> i32;
        fn NtQueryValueKey(
            key: *mut c_void,
            name: *const UnicodeString,
            class: u32,
            info: *mut c_void,
            len: u32,
            ret: *mut u32,
        ) -> i32;
        fn NtClose(h: *mut c_void) -> i32;
        fn NtCreateKey(
            key: *mut *mut c_void,
            access: u32,
            attr: *const ObjectAttributes,
            index: u32,
            class: *const UnicodeString,
            options: u32,
            disposition: *mut u32,
        ) -> i32;
        fn NtSetValueKey(
            key: *mut c_void,
            name: *const UnicodeString,
            index: u32,
            ty: u32,
            data: *const c_void,
            len: u32,
        ) -> i32;
        fn NtDeleteKey(key: *mut c_void) -> i32;
        fn NtEnumerateValueKey(
            key: *mut c_void,
            index: u32,
            class: u32,
            info: *mut c_void,
            len: u32,
            ret: *mut u32,
        ) -> i32;
        fn RtlGetCurrentPeb() -> *mut c_void;
        fn RtlOpenCurrentUser(access: u32, key: *mut *mut c_void) -> i32;
        fn NtQueryAttributesFile(attr: *const ObjectAttributes, info: *mut c_void) -> i32;
    }

    /// KEY_READ | KEY_WOW64_64KEY: win32u writes the 64-bit view only, and a 32-bit process
    /// would otherwise be redirected to Wow6432Node.
    const KEY_READ: u32 = 0x2_0019 | 0x100;
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    const KEY_BASIC_INFORMATION: u32 = 0;
    const KEY_VALUE_PARTIAL_INFORMATION: u32 = 2;
    const REG_SZ: u32 = 1;
    const REG_DWORD: u32 = 4;
    const REG_QWORD: u32 = 11;

    struct Key {
        h: *mut c_void,
    }

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: a key handle this struct opened.
            unsafe { NtClose(self.h) };
        }
    }

    fn ustr(s: &[u16]) -> UnicodeString {
        let bytes = (s.len() * 2).min(u16::MAX as usize & !1) as u16;
        UnicodeString {
            length: bytes,
            max: bytes,
            buf: s.as_ptr(),
        }
    }

    fn open(root: Option<&Key>, path: &str) -> Option<Key> {
        let w: Vec<u16> = path.encode_utf16().collect();
        let name = ustr(&w);
        let oa = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root: root.map_or(std::ptr::null_mut(), |k| k.h),
            name: &name,
            attributes: OBJ_CASE_INSENSITIVE,
            sd: std::ptr::null(),
            qos: std::ptr::null(),
        };
        let mut h = std::ptr::null_mut();
        // SAFETY: valid out pointer, attributes and name (`w` outlives the call).
        (unsafe { NtOpenKey(&mut h, KEY_READ, &oa) } >= 0 && !h.is_null()).then_some(Key { h })
    }

    /// The name of subkey `i` (KEY_BASIC_INFORMATION: LastWriteTime 8, TitleIndex 4,
    /// NameLength 4, then the name).
    fn subkey(k: &Key, i: u32) -> Result<String, i32> {
        let mut b = [0u64; 66];
        let mut len = 0u32;
        // SAFETY: `b` is 528 writable bytes, the size passed.
        let st = unsafe {
            NtEnumerateKey(
                k.h,
                i,
                KEY_BASIC_INFORMATION,
                b.as_mut_ptr().cast(),
                528,
                &mut len,
            )
        };
        if st < 0 {
            return Err(st);
        }
        // SAFETY: plain bytes of the buffer above.
        let bytes = unsafe { std::slice::from_raw_parts(b.as_ptr().cast::<u8>(), 528) };
        let n = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        let name: Vec<u16> = bytes[16..16 + n.min(512)]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        // a bad name is skipped like any other per-index error (-1: not NO_MORE_ENTRIES)
        String::from_utf16(&name).map_err(|_| -1)
    }

    /// A value's type and data (KEY_VALUE_PARTIAL_INFORMATION: TitleIndex 4, Type 4,
    /// DataLength 4, then the data).
    fn value(k: &Key, name: &str) -> Option<(u32, Vec<u8>)> {
        let w: Vec<u16> = name.encode_utf16().collect();
        let n = ustr(&w);
        let mut b = [0u64; 66];
        let mut len = 0u32;
        // SAFETY: `b` is 528 writable bytes, the size passed; `w` outlives the call.
        let st = unsafe {
            NtQueryValueKey(
                k.h,
                &n,
                KEY_VALUE_PARTIAL_INFORMATION,
                b.as_mut_ptr().cast(),
                528,
                &mut len,
            )
        };
        if st < 0 {
            return None;
        }
        // SAFETY: plain bytes of the buffer above.
        let bytes = unsafe { std::slice::from_raw_parts(b.as_ptr().cast::<u8>(), 528) };
        let ty = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        let dl = (u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize).min(528 - 12);
        Some((ty, bytes[12..12 + dl].to_vec()))
    }

    /// A REG_SZ value of the current user's key `path` (relative to HKCU), read with ntdll alone
    /// (no advapi32, no loader call: safe from any thread).
    pub(super) fn user_string(path: &str, name: &str) -> Option<String> {
        let mut h = std::ptr::null_mut();
        // SAFETY: valid out pointer; the handle is closed by `Key`'s drop.
        if unsafe { RtlOpenCurrentUser(KEY_READ, &mut h) } < 0 || h.is_null() {
            return None;
        }
        let root = Key { h };
        string(&open(Some(&root), path)?, name)
    }

    /// REG_DWORD data, zero-extended when short (win32u's VendorId/DeviceId are 2 bytes).
    fn dword(k: &Key, name: &str) -> Option<u32> {
        match value(k, name)? {
            (REG_DWORD, d) => super::le_int::<4>(&d).map(|v| v as u32),
            _ => None,
        }
    }

    fn qword(k: &Key, name: &str) -> Option<u64> {
        match value(k, name)? {
            (REG_QWORD, d) => super::le_int::<8>(&d),
            _ => None,
        }
    }

    fn string(k: &Key, name: &str) -> Option<String> {
        match value(k, name)? {
            (REG_SZ, d) => {
                let w: Vec<u16> = d
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_le_bytes(c))
                    .take_while(|&c| c != 0)
                    .collect();
                String::from_utf16(&w).ok()
            }
            _ => None,
        }
    }

    /// Makes win32u write this session's display devices. The DirectX adapter key is volatile
    /// (sysparams.c write_gpu_to_registry, REG_OPTION_VOLATILE): it exists only once a process of
    /// the running wineserver has enumerated the displays, while the class and PCI keys persist in
    /// the prefix. A process that asks DXGI before any display call (a console tool, a game's GPU
    /// check before its first window) would otherwise find no adapter and keep the fallback for
    /// life (probe 2026-11-03: 0 adapter keys before EnumDisplayDevicesW, 1 after). Wine's own
    /// dxgi/wined3d enumerate the displays the same way. user32 is a static import (windows-link
    /// raw-dylib), so no loader call of ours, but the enumeration (win32u lock_display_devices)
    /// can load the display driver, which takes the loader lock: callers skip it when this
    /// thread holds that lock ([`loader_lock_held`]).
    fn wake_display_devices() {
        use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
        let mut dd = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: a NULL device name (the adapters) and a sized out struct.
        let _ = unsafe { EnumDisplayDevicesW(windows::core::PCWSTR::null(), 0, &mut dd, 0) };
    }

    /// Whether this thread holds the loader lock: PEB->LoaderLock's OwningThread is our thread
    /// id. A plain read of the critical section (no ntdll lock call): only the owner stores its
    /// own id there, and LeaveCriticalSection clears it before the lock is released, so another
    /// thread's racing update can never make it equal ours.
    pub(super) fn loader_lock_held() -> bool {
        use windows::Win32::System::Threading::{CRITICAL_SECTION, GetCurrentThreadId};
        /// PEB.LoaderLock (winternl.h: 0x0a0 in the 32-bit PEB, 0x110 in the 64-bit one).
        const LOADER_LOCK: usize = if cfg!(target_pointer_width = "64") {
            0x110
        } else {
            0xa0
        };
        // SAFETY: plain call; the PEB of the running process.
        let peb = unsafe { RtlGetCurrentPeb() };
        if peb.is_null() {
            return false;
        }
        // SAFETY: PEB.LoaderLock is a pointer-aligned pointer field inside the PEB.
        let cs = unsafe {
            std::ptr::read_volatile(
                peb.cast::<u8>()
                    .add(LOADER_LOCK)
                    .cast::<*const CRITICAL_SECTION>(),
            )
        };
        if cs.is_null() {
            return false;
        }
        // SAFETY: the loader's critical section lives for the whole process; its owner field
        // is a pointer-sized, aligned word (read as racy plain data, see above).
        let owner = unsafe { std::ptr::read_volatile(&raw const (*cs).OwningThread) }.0 as usize;
        // SAFETY: plain call.
        let me = unsafe { GetCurrentThreadId() } as usize;
        owner != 0 && owner == me
    }

    /// KEY_READ | KEY_SET_VALUE | KEY_CREATE_SUB_KEY | DELETE, 64-bit view.
    const KEY_WRITE_DELETE: u32 = KEY_READ | 0x2 | 0x4 | 0x1_0000;
    const REG_OPTION_VOLATILE: u32 = 1;
    const NGX_KEYS: [&str; 3] = [
        r"\Registry\Machine\Software\NVIDIA Corporation",
        "Global",
        "NGXCore",
    ];

    fn attrs(root: Option<&Key>, name: &UnicodeString) -> ObjectAttributes {
        ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root: root.map_or(std::ptr::null_mut(), |k| k.h),
            name,
            attributes: OBJ_CASE_INSENSITIVE,
            sd: std::ptr::null(),
            qos: std::ptr::null(),
        }
    }

    /// Opens (`create`: creates, volatile) key `path` below `root` for writing and deleting.
    fn open_rw(root: Option<&Key>, path: &str, create: bool) -> Option<Key> {
        let w: Vec<u16> = path.encode_utf16().collect();
        let name = ustr(&w);
        let oa = attrs(root, &name);
        let mut h = std::ptr::null_mut();
        // SAFETY: valid out pointer, attributes and name (`w` outlives the call).
        let st = unsafe {
            if create {
                NtCreateKey(
                    &mut h,
                    KEY_WRITE_DELETE,
                    &oa,
                    0,
                    std::ptr::null(),
                    REG_OPTION_VOLATILE,
                    std::ptr::null_mut(),
                )
            } else {
                NtOpenKey(&mut h, KEY_WRITE_DELETE, &oa)
            }
        };
        (st >= 0 && !h.is_null()).then_some(Key { h })
    }

    /// Whether key `k` holds no subkey and no value.
    fn empty(k: &Key) -> bool {
        let mut b = [0u64; 66];
        let mut len = 0u32;
        const STATUS_NO_MORE_ENTRIES: i32 = 0x8000_001Au32 as i32;
        // SAFETY: `b` is 528 writable bytes, the size passed.
        let st = unsafe { NtEnumerateValueKey(k.h, 0, 0, b.as_mut_ptr().cast(), 528, &mut len) };
        let no_value = st == STATUS_NO_MORE_ENTRIES;
        no_value && subkey(k, 0).is_err()
    }

    /// The 64-bit system32, where the controller puts the forwarder: a 32-bit process reaches it
    /// as sysnative (its own system32 is syswow64, where the file never is).
    #[cfg(target_pointer_width = "64")]
    const NGX_FORWARDER_NT_PATH: &str = r"\??\C:\windows\system32\_nvngx.dll";
    #[cfg(target_pointer_width = "32")]
    const NGX_FORWARDER_NT_PATH: &str = r"\??\C:\windows\sysnative\_nvngx.dll";

    /// Query [`NGX_FORWARDER_NT_PATH`] using only ntdll (safe in `DllMain` under the
    /// loader lock) and return the raw `NTSTATUS`.
    fn nvngx_query_status() -> i32 {
        let w: Vec<u16> = NGX_FORWARDER_NT_PATH.encode_utf16().collect();
        let name = ustr(&w);
        let oa = attrs(None, &name);
        // FILE_BASIC_INFORMATION is 40 bytes, 8-byte aligned on all Windows ABIs.
        let mut info = [0u64; 5];
        // SAFETY: valid ObjectAttributes (`w` outlives the call) and 40-byte writable
        // FILE_BASIC_INFORMATION buffer.
        unsafe { NtQueryAttributesFile(&oa, info.as_mut_ptr().cast()) }
    }

    pub(super) fn sync_ngx_core(on: bool) {
        if on {
            let dir: Vec<u16> = super::NGX_CORE_DIR
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let value: Vec<u16> = "FullPath".encode_utf16().collect();
            let Some(vendor) = open_rw(None, NGX_KEYS[0], true) else {
                return;
            };
            let Some(global) = open_rw(Some(&vendor), NGX_KEYS[1], true) else {
                return;
            };
            let Some(core) = open_rw(Some(&global), NGX_KEYS[2], true) else {
                return;
            };
            if string(&core, "FullPath").is_some_and(|s| s != super::NGX_CORE_DIR) {
                return;
            }
            let n = ustr(&value);
            // SAFETY: `dir` (NUL-terminated UTF-16) outlives the call; the length is its size.
            unsafe {
                NtSetValueKey(
                    core.h,
                    &n,
                    0,
                    REG_SZ,
                    dir.as_ptr().cast(),
                    (dir.len() * 2) as u32,
                )
            };
            return;
        }
        if !super::ngx_core_may_delete(nvngx_query_status()) {
            return;
        }
        let Some(vendor) = open_rw(None, NGX_KEYS[0], false) else {
            return;
        };
        let Some(global) = open_rw(Some(&vendor), NGX_KEYS[1], false) else {
            return;
        };
        let Some(core) = open_rw(Some(&global), NGX_KEYS[2], false) else {
            return;
        };
        if string(&core, "FullPath").as_deref() != Some(super::NGX_CORE_DIR) {
            return;
        }
        // SAFETY: an open key handle with DELETE access (deleting marks it; the handle stays
        // valid until `Key`'s drop closes it).
        unsafe { NtDeleteKey(core.h) };
        drop(core);
        for k in [&global, &vendor] {
            if empty(k) {
                // SAFETY: as above.
                unsafe { NtDeleteKey(k.h) };
            }
        }
    }

    /// The registry identity; `wake` first has win32u write the display device keys (never
    /// under the loader lock: the enumeration can LoadLibrary the display driver).
    pub(super) fn read(wake: bool) -> Option<Ident> {
        if wake {
            wake_display_devices();
        }
        let dx = open(None, r"\Registry\Machine\Software\Microsoft\DirectX");
        // the first adapter key that names a vendor (win32u writes one per GPU)
        let adapter = dx.as_ref().and_then(|dx| {
            super::subkey_names(16, |i| subkey(dx, i))
                .iter()
                .filter(|n| n.starts_with('{'))
                .filter_map(|n| open(Some(dx), n))
                .find(|k| dword(k, "VendorId").is_some())
        });
        let parts = adapter.as_ref().map(|k| super::AdapterParts {
            vendor: dword(k, "VendorId"),
            device: dword(k, "DeviceId"),
            subsys: dword(k, "SubSysId"),
            revision: dword(k, "RevId"),
            name: string(k, "Description"),
            driver_qword: qword(k, "DriverVersion"),
        });
        // without the adapter key the read failed: skip the class key
        parts.as_ref()?;
        // \0000: VMMate lists one GPU (winemagic's add_gpu / winemac's single Metal device),
        // so the first display class instance is the adapter the DirectX key describes
        let class = open(
            None,
            r"\Registry\Machine\System\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0000",
        );
        let c = class.as_ref();
        let name = c.and_then(|k| string(k, "DriverDesc"));
        let driver = c.and_then(|k| string(k, "DriverVersion"));
        super::assemble(parts, name.as_deref(), driver.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_versions() {
        assert_eq!(
            parse_driver_version("35.0.10.1000"),
            Some(35 << 48 | 10 << 16 | 1000)
        );
        assert_eq!(
            parse_driver_version(" 1.2.3.4 "),
            Some(0x0001_0002_0003_0004)
        );
        assert_eq!(parse_driver_version("35.0.10"), None);
        assert_eq!(parse_driver_version("35.0.10.1000.1"), None);
        assert_eq!(parse_driver_version("35.0.10.70000"), None);
        assert_eq!(parse_driver_version("a.b.c.d"), None);
        assert_eq!(Ident::fallback().driver_version_string(), DEFAULT_DRIVER);
    }

    #[test]
    fn fallback_is_apple_and_new() {
        let f = Ident::fallback();
        assert_eq!(f.vendor, VENDOR_APPLE);
        // newer than any "outdated driver" threshold: a WDDM 3.x (Windows 11) number
        assert!(f.driver_version >> 48 >= 31);
        assert_ne!(f.driver_version, 0x0001_0000_0000_0000);
    }

    #[test]
    fn parts_override_and_fall_back() {
        let i = Ident::from_parts(
            Some(0x106b),
            Some(0x0208),
            None,
            None,
            Some("Apple M2"),
            None,
            Some("35.0.10.1000"),
        );
        assert_eq!(
            (i.vendor, i.device, i.name.as_str()),
            (0x106b, 0x0208, "Apple M2")
        );
        let j = Ident::from_parts(
            Some(0),
            Some(0),
            None,
            None,
            Some("  "),
            Some(0),
            Some("bad"),
        );
        assert_eq!(j, Ident::fallback());
    }

    #[test]
    fn qword_driver_version_wins() {
        let q = 0x0023_0000_000f_1ff4; // what win32u writes in the DirectX key
        let i = Ident::from_parts(None, None, None, None, None, Some(q), Some("35.0.10.1000"));
        assert_eq!(i.driver_version_string(), "35.0.15.8180");
    }

    #[test]
    fn cache_keeps_the_first_answer_handed_out() {
        // a failed read outside the loader lock hands out the fallback, and that stays the
        // answer (DXGI and D3D9 agree)
        let c = Cache::new();
        assert_eq!(
            c.get(false, |wake| {
                assert!(wake, "outside the loader lock the read wakes the displays");
                None
            }),
            &Ident::fallback()
        );
        assert_eq!(
            c.get(false, |_| panic!("read after an answer was handed out")),
            &Ident::fallback()
        );
        assert_eq!(
            c.get(true, |_| panic!("read after the final answer")),
            &Ident::fallback()
        );
        // a found identity is read once
        let d = Cache::new();
        let mut m2 = Ident::fallback();
        m2.name = "Apple M2".into();
        assert_eq!(d.get(false, move |_| Some(m2)).name, "Apple M2");
        assert_eq!(d.get(false, |_| panic!("read again")).name, "Apple M2");
    }

    #[test]
    fn loader_lock_answer_is_provisional_and_upgraded_once() {
        let mut m2 = Ident::fallback();
        m2.name = "Apple M2".into();
        // under the loader lock: no wake, and a miss is a provisional fallback
        let c = Cache::new();
        assert_eq!(
            c.get(true, |wake| {
                assert!(!wake, "no display enumeration under the loader lock");
                None
            }),
            &Ident::fallback()
        );
        // further calls under the lock keep the provisional answer without reading again
        assert_eq!(
            c.get(true, |_| panic!("provisional answer read again")),
            &Ident::fallback()
        );
        // the first call outside the lock reads with the wake and fixes the final answer
        let m = m2.clone();
        assert_eq!(
            c.get(false, move |wake| {
                assert!(wake);
                Some(m)
            })
            .name,
            "Apple M2"
        );
        // upgraded once: final for every caller, under the lock or not
        assert_eq!(
            c.get(false, |_| panic!("final read again")).name,
            "Apple M2"
        );
        assert_eq!(c.get(true, |_| panic!("final read again")).name, "Apple M2");

        // a registry hit under the loader lock is the real identity: final at once
        let d = Cache::new();
        let m = m2.clone();
        assert_eq!(d.get(true, move |_| Some(m)).name, "Apple M2");
        assert_eq!(
            d.get(false, |_| panic!("final read again")).name,
            "Apple M2"
        );

        // the upgrade happens at most once, even when the woken read also misses
        let e = Cache::new();
        assert_eq!(e.get(true, |_| None), &Ident::fallback());
        assert_eq!(e.get(false, |_| None), &Ident::fallback());
        assert_eq!(
            e.get(false, |_| panic!("read after the final answer")),
            &Ident::fallback()
        );
    }

    #[test]
    fn partial_read_is_a_failure() {
        // the class key alone: no identity (the fallback, not a mix)
        assert_eq!(assemble(None, Some("Apple M2"), Some("35.0.10.1000")), None);
        let a = AdapterParts {
            vendor: Some(0x106b),
            device: Some(0x208),
            name: None,
            ..Default::default()
        };
        let i = assemble(Some(a), Some("Apple M2"), Some("35.0.10.1000")).unwrap();
        // the class key's DriverDesc stands in for a missing Description
        assert_eq!(
            (i.vendor, i.device, i.name.as_str()),
            (0x106b, 0x208, "Apple M2")
        );
        assert_eq!(i.driver_version_string(), "35.0.10.1000");
        let b = AdapterParts {
            vendor: Some(0x106b),
            name: Some("Apple M2 Pro".into()),
            driver_qword: Some(0x0023_0000_000f_1ff4),
            ..Default::default()
        };
        let j = assemble(Some(b), Some("other"), None).unwrap();
        assert_eq!(j.name, "Apple M2 Pro");
        assert_eq!(j.driver_version_string(), "35.0.15.8180");
    }

    #[test]
    fn short_registry_integers_zero_extend() {
        // win32u's VendorId: REG_DWORD with the two bytes of a UINT16 (probe 2026-11-03)
        assert_eq!(le_int::<4>(&[0x6b, 0x10]), Some(0x106b));
        assert_eq!(le_int::<4>(&[0x08, 0x02, 0, 0]), Some(0x208));
        assert_eq!(le_int::<4>(&[1, 2, 3, 4, 5]), Some(0x0403_0201));
        assert_eq!(le_int::<4>(&[]), None);
        assert_eq!(
            le_int::<8>(&0x0023_0000_000f_1ff4_u64.to_le_bytes()),
            Some(0x0023_0000_000f_1ff4)
        );
        assert_eq!(le_int::<8>(&[0xff; 12]), Some(u64::MAX));
    }

    #[test]
    fn enumeration_skips_errors_and_stops_at_the_end() {
        const BUFFER_OVERFLOW: i32 = 0x8000_0005_u32 as i32;
        const ACCESS_DENIED: i32 = 0xc000_0022_u32 as i32;
        let mut asked = 0;
        let names = subkey_names(16, |i| {
            asked += 1;
            match i {
                0 => Err(BUFFER_OVERFLOW),
                1 => Ok("{a}".into()),
                2 => Err(ACCESS_DENIED),
                3 => Ok("{b}".into()),
                _ => Err(STATUS_NO_MORE_ENTRIES),
            }
        });
        assert_eq!(names, ["{a}", "{b}"]);
        assert_eq!(asked, 5);
        // bounded when the list never ends
        assert_eq!(subkey_names(16, |_| Err(BUFFER_OVERFLOW)).len(), 0);
        assert_eq!(subkey_names(3, |i| Ok(i.to_string())), ["0", "1", "2"]);
    }

    #[test]
    fn cache_is_shared_across_threads() {
        let c = std::sync::Arc::new(Cache::new());
        let hs: Vec<_> = (0..8)
            .map(|t| {
                let c = c.clone();
                std::thread::spawn(move || {
                    let mut i = Ident::fallback();
                    i.device = 0x100 + t;
                    c.get(t % 2 == 0, move |_| Some(i)).device
                })
            })
            .collect();
        let got: Vec<u32> = hs.into_iter().map(|h| h.join().unwrap()).collect();
        // whichever read won, every thread sees that one
        assert!(got.iter().all(|&d| d == c.get(false, |_| None).device));
    }

    #[test]
    fn copies_truncate_and_terminate() {
        let mut w = [0xffffu16; 6];
        copy_wide(&mut w, "Apple M2 Max");
        assert_eq!(
            &w,
            &[
                b'A' as u16,
                b'p' as u16,
                b'p' as u16,
                b'l' as u16,
                b'e' as u16,
                0
            ]
        );
        let mut a = [0xffu8; 10];
        copy_ansi(&mut a, "Apple\u{e9}M2");
        assert_eq!(&a, b"Apple?M2\0\0");
        copy_ansi(&mut [], "x");
        copy_wide(&mut [], "x");
    }

    #[test]
    fn ngx_core_off_path_keeps_key_unless_nvngx_is_absent() {
        // Explicit not-found statuses delete our key.
        assert!(ngx_core_may_delete(STATUS_OBJECT_NAME_NOT_FOUND));
        assert!(ngx_core_may_delete(STATUS_OBJECT_PATH_NOT_FOUND));
        assert_eq!(STATUS_OBJECT_NAME_NOT_FOUND as u32, 0xC000_0034);
        assert_eq!(STATUS_OBJECT_PATH_NOT_FOUND as u32, 0xC000_003A);

        // File exists (STATUS_SUCCESS) or any other status keeps the key.
        assert!(!ngx_core_may_delete(0));
        assert!(!ngx_core_may_delete(0xC000_0022_u32 as i32)); // STATUS_ACCESS_DENIED
        assert!(!ngx_core_may_delete(0xC000_0043_u32 as i32)); // STATUS_SHARING_VIOLATION
        assert!(!ngx_core_may_delete(0xC000_0001_u32 as i32)); // STATUS_UNSUCCESSFUL
        assert!(!ngx_core_may_delete(1));
    }
}
