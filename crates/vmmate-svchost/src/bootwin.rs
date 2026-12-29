// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/wineboot/wineboot.c
//   Copyright (C) 2002 Andreas Mohr
//   Copyright (C) 2002 Shachar Shemesh
//! The boot step's OS side (see `boot`): registry through ntdll, sections and object
//! directories, the service host and the early desktop process, the hand-off to Wine's
//! wineboot. kernel32 + ntdll only; advapi32 is loaded for `GetUserNameW` only when the
//! profile path does not name the user (the engine's user-name rules live there).

#![allow(
    non_snake_case,
    clippy::upper_case_acronyms,
    reason = "Win32 and NT API names and structures keep their SDK spelling"
)]

use std::ffi::c_void;
use std::time::Instant;

use crate::boot::{self, Action, Val};
use crate::config::{REG_DWORD, REG_EXPAND_SZ, REG_SZ};
use crate::ndr::w;
use crate::win::{
    H, KEY_ALL_ACCESS, KEY_READ, Key, OBJ_CASE_INSENSITIVE, ObjectAttributes, REG_OPTION_VOLATILE,
    UnicodeString, last_error, ustr, wz,
};

#[repr(C)]
#[derive(Default)]
struct ProcessInformation {
    process: H,
    thread: H,
    pid: u32,
    tid: u32,
}

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    x_size: u32,
    y_size: u32,
    x_chars: u32,
    y_chars: u32,
    fill: u32,
    flags: u32,
    show: u16,
    cb_reserved2: u16,
    reserved2: *mut u8,
    std_in: H,
    std_out: H,
    std_err: H,
}

impl StartupInfoW {
    fn new() -> Self {
        StartupInfoW {
            cb: std::mem::size_of::<StartupInfoW>() as u32,
            reserved: std::ptr::null_mut(),
            desktop: std::ptr::null_mut(),
            title: std::ptr::null_mut(),
            x: 0,
            y: 0,
            x_size: 0,
            y_size: 0,
            x_chars: 0,
            y_chars: 0,
            fill: 0,
            flags: 0,
            show: 0,
            cb_reserved2: 0,
            reserved2: std::ptr::null_mut(),
            std_in: 0,
            std_out: 0,
            std_err: 0,
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct SystemInfo {
    arch: u16,
    reserved: u16,
    page_size: u32,
    min_app: usize,
    max_app: usize,
    active_mask: usize,
    processors: u32,
    processor_type: u32,
    granularity: u32,
    level: u16,
    revision: u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCommandLineW() -> *const u16;
    fn SetEvent(h: H) -> i32;
    fn ResetEvent(h: H) -> i32;
    fn CloseHandle(h: H) -> i32;
    fn CreateEventW(sa: *mut c_void, manual: i32, initial: i32, name: *const u16) -> H;
    fn CreateProcessW(
        app: *const u16,
        cmd: *mut u16,
        psa: *mut c_void,
        tsa: *mut c_void,
        inherit: i32,
        flags: u32,
        env: *mut c_void,
        dir: *const u16,
        si: *mut StartupInfoW,
        pi: *mut ProcessInformation,
    ) -> i32;
    fn WaitForSingleObject(h: H, ms: u32) -> u32;
    fn WaitForMultipleObjects(n: u32, hs: *const H, all: i32, ms: u32) -> u32;
    fn GetExitCodeProcess(h: H, code: *mut u32) -> i32;
    fn GetComputerNameW(buf: *mut u16, size: *mut u32) -> i32;
    fn MultiByteToWideChar(
        cp: u32,
        flags: u32,
        src: *const u8,
        n: i32,
        dst: *mut u16,
        dn: i32,
    ) -> i32;
    fn LoadLibraryW(name: *const u16) -> H;
    fn GetProcAddress(module: H, name: *const u8) -> *const c_void;
    fn GetSystemDirectoryW(buf: *mut u16, size: u32) -> u32;
    fn GetSystemWow64DirectoryW(buf: *mut u16, size: u32) -> u32;
    // The TSC calibration (x86_64 only: aarch64 has no TSC).
    #[cfg(target_arch = "x86_64")]
    fn QueryPerformanceCounter(c: *mut i64) -> i32;
    #[cfg(target_arch = "x86_64")]
    fn QueryPerformanceFrequency(f: *mut i64) -> i32;
    fn GetSystemInfo(info: *mut SystemInfo);
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateEvent(
        h: *mut H,
        access: u32,
        attr: *const ObjectAttributes,
        ty: u32,
        initial: u8,
    ) -> i32;
    fn NtOpenSection(h: *mut H, access: u32, attr: *const ObjectAttributes) -> i32;
    fn NtCreateSection(
        h: *mut H,
        access: u32,
        attr: *const ObjectAttributes,
        size: *const i64,
        protect: u32,
        attributes: u32,
        file: H,
    ) -> i32;
    fn NtMapViewOfSection(
        section: H,
        process: H,
        base: *mut *mut c_void,
        zero_bits: usize,
        commit: usize,
        offset: *const i64,
        size: *mut usize,
        inherit: u32,
        alloc: u32,
        protect: u32,
    ) -> i32;
    fn NtUnmapViewOfSection(process: H, base: *mut c_void) -> i32;
    fn NtOpenFile(
        h: *mut H,
        access: u32,
        attr: *const ObjectAttributes,
        iosb: *mut [usize; 2],
        share: u32,
        options: u32,
    ) -> i32;
    fn NtCreateDirectoryObject(h: *mut H, access: u32, attr: *const ObjectAttributes) -> i32;
    fn NtCreateSymbolicLinkObject(
        h: *mut H,
        access: u32,
        attr: *const ObjectAttributes,
        target: *const UnicodeString,
    ) -> i32;
    fn NtClose(h: H) -> i32;
    fn NtQuerySystemInformation(class: u32, buf: *mut c_void, len: u32, ret: *mut u32) -> i32;
    fn NtQuerySystemInformationEx(
        class: u32,
        input: *const c_void,
        inlen: u32,
        buf: *mut c_void,
        len: u32,
        ret: *mut u32,
    ) -> i32;
    fn NtPowerInformation(
        level: u32,
        inbuf: *mut c_void,
        inlen: u32,
        outbuf: *mut c_void,
        outlen: u32,
    ) -> i32;
    fn NtOpenProcessToken(process: H, access: u32, token: *mut H) -> i32;
    fn NtQueryInformationToken(
        token: H,
        class: u32,
        buf: *mut c_void,
        len: u32,
        ret: *mut u32,
    ) -> i32;
    fn NtEnumerateValueKey(
        key: H,
        index: u32,
        class: u32,
        buf: *mut c_void,
        len: u32,
        ret: *mut u32,
    ) -> i32;
    fn RtlOpenCurrentUser(access: u32, key: *mut H) -> i32;
    fn RtlGetVersion(info: *mut c_void) -> i32;
}

const INFINITE: u32 = u32::MAX;
const WAIT_OBJECT_0: u32 = 0;
const EVENT_ALL_ACCESS: u32 = 0x001f_0003;
const SECTION_ALL_ACCESS: u32 = 0x000f_001f;
const OBJ_INHERIT: u32 = 0x2;
const OBJ_PERMANENT: u32 = 0x10;
const OBJ_OPENIF: u32 = 0x80;
const DETACHED_PROCESS: u32 = 0x8;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const DIRECTORY_ALL_ACCESS: u32 = 0x000f_000f;
const SYMBOLIC_LINK_ALL_ACCESS: u32 = 0x000f_0001;
const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
/// Desktop readiness: win32u waits 10 s for a desktop process to go idle.
const DESKTOP_IDLE_MS: u32 = 10_000;
const DELEGATED: &str = "VMMATE_BOOT_DELEGATED";

fn attr(name: &UnicodeString, attributes: u32, root: H) -> ObjectAttributes {
    ObjectAttributes {
        len: std::mem::size_of::<ObjectAttributes>() as u32,
        root,
        name,
        attributes,
        sd: std::ptr::null_mut(),
        qos: std::ptr::null_mut(),
    }
}

fn wide_str(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn utf16_value(d: &[u8]) -> String {
    let u: Vec<u16> = d
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&u)
}

fn set_str(k: &Key, name: &str, value: &str) {
    k.set(name, REG_SZ, &wide_str(value));
}

/// Open or create every component of `path` under `root` with `options` (what
/// `RegCreateKeyEx` does for missing parents).
fn create_path(root: Option<&Key>, path: &str, options: u32) -> Option<Key> {
    if let Some(k) = Key::open(root, &w(path), KEY_ALL_ACCESS, Some(options)) {
        return Some(k);
    }
    let mut cur: Option<Key> = None;
    let mut prefix = String::new();
    for (i, part) in path.split('\\').filter(|p| !p.is_empty()).enumerate() {
        if path.starts_with('\\') {
            prefix.push('\\');
            prefix.push_str(part);
            if i < 1 {
                continue; // "\Registry" itself
            }
            cur = Some(Key::open(None, &w(&prefix), KEY_ALL_ACCESS, Some(options))?);
        } else {
            let next = Key::open(
                cur.as_ref().or(root),
                &w(part),
                KEY_ALL_ACCESS,
                Some(options),
            )?;
            cur = Some(next);
        }
    }
    cur
}

fn has_values(k: &Key) -> bool {
    let mut buf = [0u8; 64];
    let mut len = 0u32;
    // SAFETY: k.0 is an open key handle (Key owns it); buf is 64 writable bytes and its length is
    // passed; len is a valid out value.
    let st = unsafe {
        NtEnumerateValueKey(
            k.0,
            0,
            0,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut len,
        )
    };
    st >= 0 || st as u32 == STATUS_BUFFER_OVERFLOW || st as u32 == 0xc000_0023
}

fn ansi(b: &[u8]) -> String {
    if b.is_empty() {
        return String::new();
    }
    let n = b.len().min(4096) as i32;
    let mut out = vec![0u16; n as usize];
    // SAFETY: src is b (at least n bytes, n <= b.len()); dst is out, n u16s long, and n is passed as
    // its capacity.
    let got = unsafe { MultiByteToWideChar(0, 0, b.as_ptr(), n, out.as_mut_ptr(), n) };
    out.truncate(got.max(0) as usize);
    String::from_utf16_lossy(&out)
}

pub fn is_boot() -> bool {
    boot::is_wineboot(&command_line())
}

fn command_line() -> String {
    // SAFETY: GetCommandLineW returns this process's NUL-terminated command line (static for the
    // process); the loop stops at its NUL, so p..p+n is readable.
    unsafe {
        let p = GetCommandLineW();
        if p.is_null() {
            return String::new();
        }
        let mut n = 0;
        while *p.add(n) != 0 && n < 32768 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }
}

pub fn main() -> i32 {
    crate::win::init_log();
    let cmd = command_line();
    let t0 = Instant::now();
    if boot::action(&cmd) == Action::Delegate {
        return delegate(&cmd).unwrap_or(1);
    }
    if let Some(why) = pending_work() {
        crate::trace!("boot", "{why}: Wine's wineboot does this boot");
        if let Some(code) = delegate(&cmd) {
            return code;
        }
        crate::err!(
            "boot",
            "Wine's wineboot is not reachable; booting without: {why}"
        );
    }
    let code = fast_boot();
    crate::trace!("boot", "done in {:?}", t0.elapsed());
    code
}

// ---------- hand-off ----------

/// Run Wine's builtin wineboot with our command line (the environment's override picks
/// ours; `WINEDLLOVERRIDES` in the child's unix environment, through the engine's
/// `__CX_UNIX_*` promotion, picks the builtin, as vmmate-desktop hands off to Wine's
/// explorer) and return its exit code. None if it could not be started or would recurse.
fn delegate(cmd: &str) -> Option<i32> {
    if std::env::var_os(DELEGATED).is_some() {
        crate::err!("delegate", "wineboot.exe=b did not load Wine's builtin");
        return None;
    }
    let mut env: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("WINEDLLOVERRIDES")
                && !k.eq_ignore_ascii_case("__CX_UNIX_WINEDLLOVERRIDES")
        })
        .collect();
    let overrides = match std::env::var("WINEDLLOVERRIDES")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        Some(e) => format!("{};wineboot.exe=b", e.trim()),
        None => "wineboot.exe=b".to_string(),
    };
    env.push(("WINEDLLOVERRIDES".into(), overrides.clone()));
    env.push(("__CX_UNIX_WINEDLLOVERRIDES".into(), overrides));
    env.push((DELEGATED.into(), "1".into()));
    let block = env_block(env.iter().map(|(k, v)| format!("{k}={v}")));
    let app = wz("C:\\windows\\system32\\wineboot.exe");
    let mut line = wz(cmd);
    let mut si = StartupInfoW::new();
    let mut pi = ProcessInformation::default();
    // SAFETY: app and line are NUL-terminated (wz) and line is mutable as CreateProcessW requires;
    // block is a UTF-16 environment block ending in two NULs (env_block); si (cb set) and pi
    // are valid; all outlive the call.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1,
            CREATE_UNICODE_ENVIRONMENT,
            block.as_ptr() as *mut c_void,
            std::ptr::null(),
            &mut si,
            &mut pi,
        )
    };
    if ok == 0 {
        crate::err!("delegate", "cannot start Wine's wineboot: {}", last_error());
        return None;
    }
    // SAFETY: pi holds the thread and process handles CreateProcessW just returned; each is closed
    // once, and code is a valid out value.
    unsafe {
        CloseHandle(pi.thread);
        WaitForSingleObject(pi.process, INFINITE);
        let mut code = 0u32;
        GetExitCodeProcess(pi.process, &mut code);
        CloseHandle(pi.process);
        Some(code as i32)
    }
}

fn env_block(vars: impl Iterator<Item = String>) -> Vec<u16> {
    let mut block: Vec<u16> = Vec::new();
    for v in vars {
        block.extend(v.encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

/// Work the fast boot does not do; Some(reason) hands the boot to Wine's wineboot.
fn pending_work() -> Option<String> {
    // Prefix update (wine.inf newer than the stamp): rundll32 + setupapi, Wine's job.
    let inf = std::env::var("WINEBUILDDIR")
        .ok()
        .map(|d| format!("{d}\\loader\\wine.inf"))
        .or_else(|| {
            std::env::var("WINEDATADIR")
                .ok()
                .map(|d| format!("{d}\\wine.inf"))
        });
    if let (Some(inf), Ok(config)) = (inf, std::env::var("WINECONFIGDIR")) {
        let mtime = std::fs::metadata(boot::win32_path(&inf))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        if let Some(mtime) = mtime {
            let stamp =
                std::fs::read(boot::win32_path(&format!("{config}\\.update-timestamp"))).ok();
            if boot::needs_update(stamp.as_deref(), mtime) {
                return Some("prefix update".into());
            }
        }
    }
    if std::fs::metadata("C:\\windows\\wininit.ini").is_ok() {
        return Some("wininit.ini".into());
    }
    let session = "\\Registry\\Machine\\System\\CurrentControlSet\\Control\\Session Manager";
    if let Some(k) = Key::open(None, &w(session), KEY_READ, None)
        && k.get("PendingFileRenameOperations").is_some()
    {
        return Some("PendingFileRenameOperations".into());
    }
    for view in ["Software", "Software\\Wow6432Node"] {
        for run in ["RunServicesOnce", "RunServices", "RunOnce"] {
            let p =
                format!("\\Registry\\Machine\\{view}\\Microsoft\\Windows\\CurrentVersion\\{run}");
            if let Some(k) = Key::open(None, &w(&p), KEY_READ, None)
                && has_values(&k)
            {
                return Some(format!("{view}\\...\\{run} entries"));
            }
        }
    }
    let winlogon = "\\Registry\\Machine\\Software\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon";
    let cache = Key::open(None, &w(winlogon), KEY_READ, None)
        .and_then(|k| k.get("SFCDllCacheDir"))
        .filter(|(t, _)| *t == REG_SZ || *t == REG_EXPAND_SZ)
        .map(|(_, d)| utf16_value(&d))
        .unwrap_or_else(|| format!("{}\\dllcache", system_dir()));
    if std::fs::read_dir(&cache).is_ok_and(|mut d| d.next().is_some()) {
        return Some("DLL cache files".into());
    }
    None
}

fn system_dir() -> String {
    let mut buf = [0u16; 260];
    // SAFETY: buf is 260 writable u16s and its length is passed.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

// ---------- the fast boot ----------

fn fast_boot() -> i32 {
    let name = w("\\KernelObjects\\__wineboot_event");
    let uname = ustr(&name);
    let a = attr(&uname, OBJ_OPENIF | OBJ_INHERIT, 0);
    let mut event: H = 0;
    // SAFETY: event is a valid out handle; a's UNICODE_STRING borrows name, alive across the call.
    let st = unsafe { NtCreateEvent(&mut event, EVENT_ALL_ACCESS, &a, 0, 0) };
    if st < 0 {
        crate::err!("boot", "cannot open the boot event: {st:#x}");
    } else {
        // SAFETY: event is the event handle NtCreateEvent just returned.
        unsafe { ResetEvent(event) };
    }
    let t0 = Instant::now();
    // The service host is what every boot waits for, so it starts first; it needs nothing
    // from the keys below (Wine's wineboot wrote them before starting services.exe, but
    // the Rust host reads only the Services keys and the prefix's drives).
    let services = std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(start_services)
        .ok();
    let known = std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(known_dlls)
        .ok();
    // The desktop process is the longest part of a GUI boot (the wineserver's first win32u
    // initialisation, the display driver, GPU enumeration): it starts as soon as the
    // environment it inherits is known.
    computer_name_keys();
    host_fonts();
    let volatile = volatile_environment();
    let desktop = (std::env::var("VMMATE_BOOT_DESKTOP").as_deref() == Ok("1"))
        .then(|| start_desktop(&volatile))
        .flatten();
    crate::trace!("boot", "volatile environment at {:?}", t0.elapsed());
    user_shared_data();
    hardware_keys();
    dyn_data_keys();
    proxy_default();
    crate::trace!("boot", "keys done at {:?}", t0.elapsed());
    if let Some(t) = known {
        let _ = t.join();
    }
    if let Some(t) = services {
        let _ = t.join();
    }
    crate::trace!("boot", "services and known dlls at {:?}", t0.elapsed());
    if let Some((process, idle)) = desktop {
        let t = Instant::now();
        // SAFETY: the array of two live handles (the idle event and the desktop process) outlives the
        // call, and 2 is its length.
        let r = unsafe { WaitForMultipleObjects(2, [idle, process].as_ptr(), 0, DESKTOP_IDLE_MS) };
        match r {
            WAIT_OBJECT_0 => crate::trace!("boot", "desktop ready after {:?} more", t.elapsed()),
            1 => crate::err!("boot", "the desktop process exited during start"),
            _ => crate::err!("boot", "the desktop process is not idle after 10 s"),
        }
        // SAFETY: idle and process are owned here (start_desktop handed them over); each closed once.
        unsafe {
            CloseHandle(idle);
            CloseHandle(process);
        }
    }
    if event != 0 {
        // SAFETY: event is the boot event handle created above and owned here; closed once.
        unsafe {
            SetEvent(event);
            NtClose(event);
        }
    }
    0
}

/// The version fields of `KUSER_SHARED_DATA` (ntdll fills the rest).
fn user_shared_data() {
    let name = w("\\KernelObjects\\__wine_user_shared_data");
    let uname = ustr(&name);
    let a = attr(&uname, OBJ_OPENIF, 0);
    let mut section: H = 0;
    // SAFETY: section is a valid out handle; a's UNICODE_STRING borrows name, alive across the call.
    let st = unsafe { NtOpenSection(&mut section, SECTION_ALL_ACCESS, &a) };
    if st < 0 {
        crate::err!("user_shared_data", "cannot open the section: {st:#x}");
        return;
    }
    // RTL_OSVERSIONINFOEXW.
    let mut v = [0u8; 284];
    v[0..4].copy_from_slice(&284u32.to_le_bytes());
    // SAFETY: v is 284 writable bytes, an RTL_OSVERSIONINFOEXW whose size field says 284.
    let st = unsafe { RtlGetVersion(v.as_mut_ptr().cast()) };
    let mut base: *mut c_void = std::ptr::null_mut();
    let mut size: usize = 0x1000;
    // SAFETY: section is the open section handle; base and size are valid in/out values; a null
    // offset maps from the start; -1 is the current process.
    let mapped = unsafe {
        NtMapViewOfSection(
            section,
            -1,
            &mut base,
            0,
            0,
            std::ptr::null(),
            &mut size,
            1,
            0,
            4, // PAGE_READWRITE
        )
    };
    // SAFETY: section is owned here; the mapped view stays valid after its handle is closed.
    unsafe { NtClose(section) };
    if mapped < 0 || base.is_null() || size < 0x2d4 || st < 0 {
        crate::err!("user_shared_data", "cannot map it: {mapped:#x}");
        return;
    }
    let rd = |o: usize| u32::from_le_bytes(v[o..o + 4].try_into().unwrap());
    let (major, minor, build) = (rd(4), rd(8), rd(12));
    let suite = u16::from_le_bytes([v[280], v[281]]) as u32;
    let product = v[282] as u32;
    // SAFETY: a mapped view of at least 0x1000 bytes; the offsets are KUSER_SHARED_DATA's.
    unsafe {
        let p = base.cast::<u8>();
        let put = |o: usize, x: u32| p.add(o).cast::<u32>().write_unaligned(x);
        put(0x260, build);
        put(0x264, product);
        p.add(0x268).write(1);
        put(0x26c, major);
        put(0x270, minor);
        put(0x2d0, suite);
        let root: Vec<u16> = wz("C:\\windows");
        std::ptr::copy_nonoverlapping(root.as_ptr(), p.add(0x30).cast::<u16>(), root.len());
        NtUnmapViewOfSection(-1, base);
    }
}

fn firmware_table() -> Vec<u8> {
    // SYSTEM_FIRMWARE_TABLE_INFORMATION: provider, action (get), table id, length, data.
    let mut size = 16 + 8192usize;
    for _ in 0..4 {
        let mut b = vec![0u8; size];
        b[0..4].copy_from_slice(&u32::from_be_bytes(*b"RSMB").to_le_bytes());
        b[4..8].copy_from_slice(&1u32.to_le_bytes());
        b[12..16].copy_from_slice(&((size - 16) as u32).to_le_bytes());
        let mut ret = 0u32;
        // SAFETY: b is `size` writable bytes and `size` is passed as its length; class 76 takes the
        // SYSTEM_FIRMWARE_TABLE_INFORMATION header written above; ret is a valid out value.
        let st =
            unsafe { NtQuerySystemInformation(76, b.as_mut_ptr().cast(), size as u32, &mut ret) };
        if st >= 0 {
            let n = (ret as usize).saturating_sub(16).min(size - 16);
            return b[16..16 + n].to_vec();
        }
        if (ret as usize) <= size || ret > (4 << 20) {
            return Vec::new();
        }
        size = ret as usize;
    }
    Vec::new()
}

fn cpu_info() -> boot::Cpu {
    let mut b = [0u8; 12];
    // SAFETY: b is 12 writable bytes, the size of SYSTEM_PROCESSOR_INFORMATION (class 1), and 12
    // is passed as the length; the return-length pointer may be null.
    unsafe { NtQuerySystemInformation(1, b.as_mut_ptr().cast(), 12, std::ptr::null_mut()) };
    let h = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    boot::Cpu {
        arch: h(0),
        level: h(2),
        revision: h(4),
        features: u32::from_le_bytes(b[8..12].try_into().unwrap()),
    }
}

/// The TSC frequency when the TSC is invariant (Wine's rule), measured against the
/// performance counter over ~2 ms; 0 otherwise.
fn tsc_hz() -> u64 {
    // SAFETY: cpuid and rdtsc exist on every x86_64 CPU (leaf 0x8000_0007 is read only after
    // checking the highest extended leaf); f, q0 and q1 are valid out values.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::{__cpuid, _rdtsc};
        if __cpuid(1).edx & (1 << 4) == 0 {
            return 0;
        }
        if __cpuid(0x8000_0000).eax < 0x8000_0007 || __cpuid(0x8000_0007).edx & (1 << 8) == 0 {
            return 0;
        }
        let mut f = 0i64;
        QueryPerformanceFrequency(&mut f);
        if f <= 0 {
            return 0;
        }
        let (mut q0, mut q1) = (0i64, 0i64);
        QueryPerformanceCounter(&mut q0);
        let t0 = _rdtsc();
        let until = Instant::now() + std::time::Duration::from_millis(2);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
        QueryPerformanceCounter(&mut q1);
        let t1 = _rdtsc();
        if q1 <= q0 {
            return 0;
        }
        ((t1 - t0) as u128 * f as u128 / (q1 - q0) as u128) as u64
    }
    #[cfg(not(target_arch = "x86_64"))]
    0
}

fn number_of_processors() -> u32 {
    let mut si = SystemInfo::default();
    // SAFETY: si is a writable SYSTEM_INFO (repr(C), Windows' layout).
    unsafe { GetSystemInfo(&mut si) };
    si.processors.max(1)
}

/// `HKLM\Hardware\Description\System` (volatile) and the processor environment values.
fn hardware_keys() {
    let table = firmware_table();
    let entries = boot::smbios_entries(&table);
    let Some(system) = create_path(
        None,
        "\\Registry\\Machine\\Hardware\\Description\\System",
        REG_OPTION_VOLATILE,
    ) else {
        crate::err!(
            "hardware_keys",
            "cannot create Hardware\\Description\\System"
        );
        return;
    };
    if let Some(bios) = Key::open(
        Some(&system),
        &w("BIOS"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    ) {
        for (name, v) in boot::bios_values(&entries) {
            match v {
                Val::Ansi(b) => set_str(&bios, name, &ansi(&b)),
                Val::Dword(d) => {
                    bios.set(name, REG_DWORD, &d.to_le_bytes());
                }
            }
        }
    }
    let cpu = cpu_info();
    let fpu = if boot::has_fpu_key(&cpu) {
        set_str(&system, "Identifier", "AT compatible");
        Key::open(
            Some(&system),
            &w("FloatingPointProcessor"),
            KEY_ALL_ACCESS,
            Some(REG_OPTION_VOLATILE),
        )
    } else {
        set_str(&system, "Identifier", "ARM processor family");
        None
    };
    set_str(&system, "SystemBiosDate", "01/01/70");
    let central = Key::open(
        Some(&system),
        &w("CentralProcessor"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    );
    let packages = boot::packages(&entries);
    if packages.is_empty() {
        return;
    }
    let mut mhz = boot::mhz(tsc_hz());
    if mhz == 0 {
        mhz = max_mhz();
    }
    let mut core = 0u32;
    for (i, p) in packages.iter().enumerate() {
        let vendor = p.vendor.as_deref().map(ansi);
        let version = p.version.as_deref().map(ansi);
        let (arch, id) = boot::cpu_identifier(&cpu, vendor.as_deref());
        for _ in 0..p.threads {
            let n = core.to_string();
            if let Some(c) = central.as_ref()
                && let Some(k) =
                    Key::open(Some(c), &w(&n), KEY_ALL_ACCESS, Some(REG_OPTION_VOLATILE))
            {
                k.set("FeatureSet", REG_DWORD, &cpu.features.to_le_bytes());
                set_str(&k, "Identifier", &id);
                if let Some(v) = &vendor {
                    set_str(&k, "VendorIdentifier", v);
                }
                if let Some(v) = &version {
                    set_str(&k, "ProcessorNameString", v);
                }
                k.set("~MHz", REG_DWORD, &mhz.to_le_bytes());
            }
            if let Some(f) = fpu.as_ref()
                && let Some(k) =
                    Key::open(Some(f), &w(&n), KEY_ALL_ACCESS, Some(REG_OPTION_VOLATILE))
            {
                set_str(&k, "Identifier", &id);
            }
            core += 1;
        }
        if i == 0
            && let Some(env) = Key::open(
                None,
                &w(
                    "\\Registry\\Machine\\System\\CurrentControlSet\\Control\\Session Manager\\Environment",
                ),
                KEY_ALL_ACCESS,
                Some(0),
            )
        {
            // Unchanged values are not rewritten by wineserver: no registry save from these.
            for (name, value) in
                boot::processor_env(&cpu, arch, &id, vendor.as_deref(), number_of_processors())
            {
                set_str(&env, name, &value);
            }
        }
    }
}

fn max_mhz() -> u32 {
    // PROCESSOR_POWER_INFORMATION { Number, MaxMhz, ... } per processor.
    let n = number_of_processors() as usize;
    let mut b = vec![0u8; 24 * n];
    // SAFETY: b is 24 * n writable bytes (one 24-byte PROCESSOR_POWER_INFORMATION per processor)
    // and its length is passed; no input buffer.
    let st = unsafe {
        NtPowerInformation(
            11,
            std::ptr::null_mut(),
            0,
            b.as_mut_ptr().cast(),
            b.len() as u32,
        )
    };
    if st < 0 {
        return 0;
    }
    u32::from_le_bytes(b[4..8].try_into().unwrap())
}

fn dyn_data_keys() {
    for k in ["PerfStats\\StatData", "Config Manager\\Enum"] {
        let _ = create_path(None, &format!("\\Registry\\DynData\\{k}"), 0);
    }
}

/// `ActiveComputerName` (volatile) from the prefix's computer name. The names themselves
/// stay what the prefix was created with (see `boot`).
fn computer_name_keys() {
    let base = "\\Registry\\Machine\\System\\CurrentControlSet\\Control\\ComputerName";
    let Some(cn) = Key::open(None, &w(base), KEY_ALL_ACCESS, None) else {
        return;
    };
    let Some((ty, data)) = Key::open(Some(&cn), &w("ComputerName"), KEY_READ, None)
        .and_then(|k| k.get("ComputerName"))
    else {
        return;
    };
    if data.is_empty() {
        return;
    }
    if let Some(a) = Key::open(
        Some(&cn),
        &w("ActiveComputerName"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    ) {
        a.set("ComputerName", ty, &data);
    }
}

/// Start the environment's services.exe (vmmate-svchost) and wait for its "started"
/// event, or its exit.
fn start_services() {
    let app = wz("C:\\windows\\system32\\services.exe");
    let mut si = StartupInfoW::new();
    let mut pi = ProcessInformation::default();
    // SAFETY: app is NUL-terminated (wz) and outlives the call; a null command line, environment
    // and directory are allowed; si (cb set) and pi are valid out structures.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1,
            DETACHED_PROCESS,
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut si,
            &mut pi,
        )
    };
    if ok == 0 {
        crate::err!(
            "start_services",
            "cannot start services.exe: {}",
            last_error()
        );
        return;
    }
    // SAFETY: pi.thread and pi.process were just returned and are owned here, each closed once; the
    // event name is a NUL-terminated temporary alive for the CreateEventW statement; the
    // handle array lives across the wait; code is a valid out value.
    unsafe {
        CloseHandle(pi.thread);
        let started = CreateEventW(
            std::ptr::null_mut(),
            1,
            0,
            wz("__wine_SvcctlStarted").as_ptr(),
        );
        let r = WaitForMultipleObjects(2, [started, pi.process].as_ptr(), 0, INFINITE);
        if r == 1 {
            let mut code = 0u32;
            GetExitCodeProcess(pi.process, &mut code);
            crate::err!("start_services", "services.exe exited: {code}");
        }
        CloseHandle(started);
        CloseHandle(pi.process);
    }
}

fn user_sid() -> Option<String> {
    let mut token: H = 0;
    // SAFETY: -1 is the current process; token is a valid out handle.
    if unsafe { NtOpenProcessToken(-1, 0x8, &mut token) } < 0 {
        return None;
    }
    let mut buf = [0u64; 64];
    let mut len = 0u32;
    // SAFETY: buf is 512 writable bytes (64 u64s) and 512 is passed as the length; len is a
    // valid out value.
    let st = unsafe { NtQueryInformationToken(token, 1, buf.as_mut_ptr().cast(), 512, &mut len) };
    // SAFETY: token was opened above and is owned here; not used after.
    unsafe { NtClose(token) };
    if st < 0 {
        return None;
    }
    // TOKEN_USER { SID_AND_ATTRIBUTES { PSID Sid; DWORD Attributes } }: the SID is in buf.
    // SAFETY: buf is 64 u64s = 512 initialised bytes, and u8 has no alignment requirement.
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), 512) };
    let sid = buf[0] as usize;
    let start = bytes.as_ptr() as usize;
    if sid < start + 16 || sid >= start + 512 {
        return None;
    }
    boot::sid_string(&bytes[sid - start..])
}

fn expand_str(s: &str) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    String::from_utf16_lossy(&crate::win::expand(&u))
}

fn user_name() -> Option<String> {
    // SAFETY: the DLL name is a NUL-terminated temporary alive for the LoadLibraryW statement;
    // GetUserNameW's C signature is BOOL (LPWSTR, LPDWORD), matching f; buf is 257 u16s and
    // n says so.
    unsafe {
        let m = LoadLibraryW(wz("advapi32.dll").as_ptr());
        if m == 0 {
            return None;
        }
        let p = GetProcAddress(m, c"GetUserNameW".as_ptr().cast());
        if p.is_null() {
            return None;
        }
        let f: unsafe extern "system" fn(*mut u16, *mut u32) -> i32 = std::mem::transmute(p);
        let mut buf = [0u16; 257];
        let mut n = buf.len() as u32;
        if f(buf.as_mut_ptr(), &mut n) == 0 {
            return None;
        }
        let n = (n as usize).saturating_sub(1).min(buf.len());
        Some(
            String::from_utf16_lossy(&buf[..n])
                .trim_end_matches('\0')
                .to_string(),
        )
    }
}

fn computer_name() -> Option<String> {
    let mut buf = [0u16; 64];
    let mut n = buf.len() as u32;
    // SAFETY: buf is 64 writable u16s and n (its length) is a valid in/out value.
    (unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut n) } != 0)
        .then(|| String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())]))
}

/// A shell folder of the user (`User Shell Folders` value, else Windows' default), its
/// directory created when missing (CSIDL_FLAG_CREATE).
fn shell_folder(usf: Option<&Key>, value: &str, default: &str, profile: &str) -> String {
    let raw = usf
        .and_then(|k| k.get(value))
        .filter(|(t, _)| *t == REG_SZ || *t == REG_EXPAND_SZ)
        .map(|(t, d)| (t, utf16_value(&d)))
        .filter(|(_, s)| !s.is_empty());
    let path = match raw {
        Some((REG_SZ, s)) => s,
        Some((_, s)) => expand_str(&boot::with_profile(&s, profile)),
        None => expand_str(&boot::with_profile(default, profile)),
    };
    if std::fs::metadata(&path).is_err() {
        let _ = std::fs::create_dir_all(&path);
    }
    path
}

/// `HKCU\Volatile Environment`; returns what was written (the early desktop's environment
/// gets it too).
fn volatile_environment() -> Vec<(&'static str, String)> {
    let mut hkcu: H = 0;
    // SAFETY: hkcu is a valid out handle; MAXIMUM_ALLOWED is a plain access mask.
    if unsafe { RtlOpenCurrentUser(MAXIMUM_ALLOWED, &mut hkcu) } < 0 {
        crate::err!("volatile_environment", "cannot open HKCU");
        return Vec::new();
    }
    let hkcu = Key(hkcu);
    let profile = user_sid()
        .and_then(|sid| {
            Key::open(
                None,
                &w(&format!(
                    "\\Registry\\Machine\\Software\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\\{sid}"
                )),
                KEY_READ,
                None,
            )
        })
        .and_then(|k| k.get("ProfileImagePath"))
        .filter(|(t, _)| *t == REG_SZ || *t == REG_EXPAND_SZ)
        .map(|(_, d)| expand_str(&utf16_value(&d)))
        .filter(|p| !p.is_empty());
    let profiles_dir = Key::open(
        None,
        &w("\\Registry\\Machine\\Software\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList"),
        KEY_READ,
        None,
    )
    .and_then(|k| k.get("ProfilesDirectory"))
    .map(|(_, d)| expand_str(&utf16_value(&d)));
    // The prefix's profile was named after the user at creation; only an unusual layout
    // costs loading advapi32 (~10 ms under Rosetta, on the desktop's critical path).
    let user = profile
        .as_deref()
        .and_then(|p| boot::user_from_profile(p, profiles_dir.as_deref()))
        .map(str::to_string)
        .or_else(user_name);
    let profile = profile.or_else(|| Some(format!("{}\\{}", profiles_dir?, user.as_deref()?)));
    if let Some(p) = &profile
        && std::fs::metadata(p).is_err()
    {
        let _ = std::fs::create_dir_all(p);
    }
    let usf = Key::open(
        Some(&hkcu),
        &w("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\User Shell Folders"),
        KEY_READ,
        None,
    );
    let (appdata, local) = match &profile {
        Some(p) => (
            Some(shell_folder(
                usf.as_ref(),
                "AppData",
                "%USERPROFILE%\\AppData\\Roaming",
                p,
            )),
            Some(shell_folder(
                usf.as_ref(),
                "Local AppData",
                "%USERPROFILE%\\AppData\\Local",
                p,
            )),
        ),
        None => (None, None),
    };
    let computer = computer_name();
    let values = boot::volatile_env(&boot::Volatile {
        appdata: appdata.as_deref(),
        profile: profile.as_deref(),
        user: user.as_deref(),
        local_appdata: local.as_deref(),
        computer: computer.as_deref(),
    });
    match Key::open(
        Some(&hkcu),
        &w("Volatile Environment"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    ) {
        Some(k) => {
            for (name, value) in &values {
                set_str(&k, name, value);
            }
        }
        None => crate::err!("volatile_environment", "cannot create the key"),
    }
    values
}

/// The host's font list into the volatile value win32u replays (engine patch 0011): the
/// controller lists the fonts natively and puts the list in the prefix; without it the first
/// GUI process of the wineserver lists them through CoreText (~110 ms on the boot's path).
fn host_fonts() {
    let Ok(config) = std::env::var("WINECONFIGDIR") else {
        return;
    };
    let path = boot::win32_path(&format!("{config}\\.vmmate-host-fonts"));
    let Ok(meta) = std::fs::metadata(&path) else {
        return;
    };
    if meta.len() > 512 * 1024 {
        return;
    }
    let Ok(list) = std::fs::read(&path) else {
        return;
    };
    if !boot::host_font_list_valid(&list) {
        crate::err!("host_fonts", "ignoring a malformed host font list");
        return;
    }
    let mut hkcu: H = 0;
    // SAFETY: hkcu is a valid out handle; MAXIMUM_ALLOWED is a plain access mask.
    if unsafe { RtlOpenCurrentUser(MAXIMUM_ALLOWED, &mut hkcu) } < 0 {
        return;
    }
    let hkcu = Key(hkcu);
    let Some(fonts) = Key::open(
        Some(&hkcu),
        &w("Software\\Wine\\Fonts"),
        KEY_ALL_ACCESS,
        None,
    ) else {
        return;
    };
    if let Some(k) = Key::open(
        Some(&fonts),
        &w("HostFonts"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    ) {
        k.set("Files", 3, &list);
    }
}

/// wininet creates `ProxyEnable` = 0 on its first use (Wine's boot calls it for "broken
/// applications" that expect the value).
fn proxy_default() {
    let mut hkcu: H = 0;
    // SAFETY: hkcu is a valid out handle; MAXIMUM_ALLOWED is a plain access mask.
    if unsafe { RtlOpenCurrentUser(MAXIMUM_ALLOWED, &mut hkcu) } < 0 {
        return;
    }
    let hkcu = Key(hkcu);
    let Some(k) = create_path(
        Some(&hkcu),
        "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings",
        0,
    ) else {
        return;
    };
    if k.get("ProxyEnable").is_none() {
        k.set("ProxyEnable", REG_DWORD, &0u32.to_le_bytes());
    }
}

// ---------- known DLLs ----------

fn dir_of(f: unsafe extern "system" fn(*mut u16, u32) -> u32) -> Option<String> {
    let mut buf = [0u16; 260];
    // SAFETY: f is GetSystemDirectoryW or GetSystemWow64DirectoryW (UINT (LPWSTR, UINT)); buf is
    // 260 writable u16s and its length is passed.
    let n = unsafe { f(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    (n > 0 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n]))
}

/// The machines this system runs: (machine, native).
fn machines() -> Vec<(u16, bool)> {
    let process: H = 0;
    let mut out = [0u32; 8];
    // SAFETY: the input is a HANDLE-sized value (process 0) of the length passed; out is 32
    // writable bytes (8 u32s) and 32 is passed; the return-length pointer may be null.
    let st = unsafe {
        NtQuerySystemInformationEx(
            181,
            (&process as *const H).cast(),
            std::mem::size_of::<H>() as u32,
            out.as_mut_ptr().cast(),
            32,
            std::ptr::null_mut(),
        )
    };
    if st < 0 {
        return vec![(0x8664, true)];
    }
    out.iter()
        .take_while(|&&m| m & 0xffff != 0)
        .map(|&m| ((m & 0xffff) as u16, m & (1 << 18) != 0))
        .collect()
}

fn open_dll(sysdir: &str, name: &str) -> Option<H> {
    let path = w(&format!("\\??\\{sysdir}\\{name}"));
    let up = ustr(&path);
    let a = attr(&up, OBJ_CASE_INSENSITIVE, 0);
    let mut h: H = 0;
    let mut io = [0usize; 2];
    // SAFETY: h and io (an IO_STATUS_BLOCK) are valid out values; a's UNICODE_STRING borrows path,
    // alive across the call.
    let st = unsafe {
        NtOpenFile(
            &mut h,
            0x8010_0000, // GENERIC_READ | SYNCHRONIZE
            &a,
            &mut io,
            1 | 4,       // FILE_SHARE_READ | FILE_SHARE_DELETE
            0x20 | 0x40, // FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE
        )
    };
    (st >= 0).then_some(h)
}

/// The import names of a DLL file, read with positioned reads of the open file (no mapping:
/// a guest truncating the file cannot fault the boot), parsed with bounds by
/// `boot::file_import_names`. Mapping the image section instead cost 4-7 ms per DLL on the
/// native engine, 250-440 ms of every boot. `None`: not followed.
fn imports_of_file(file: H) -> Option<Vec<String>> {
    use std::os::windows::fs::FileExt;
    use std::os::windows::io::FromRawHandle;
    // SAFETY: the caller keeps `file` open for this call; ManuallyDrop never closes it.
    let f = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(file as _) });
    let len = f.metadata().ok()?.len();
    boot::file_import_names(len, &mut |off, buf| {
        let mut done = 0;
        while done < buf.len() {
            match f.seek_read(&mut buf[done..], off + done as u64) {
                Ok(0) | Err(_) => return false,
                Ok(n) => done += n,
            }
        }
        true
    })
}

/// `\KnownDlls` (and `\KnownDlls32` under WoW64): one permanent image section per known
/// DLL and, for the native machine, per DLL they import; `KnownDllPath` names the
/// directory. The loader maps known DLLs from here.
fn known_dlls() {
    let t0 = Instant::now();
    let Some(key) = Key::open(
        None,
        &w("\\Registry\\Machine\\System\\CurrentControlSet\\Control\\Session Manager\\KnownDLLs"),
        KEY_READ,
        None,
    ) else {
        return;
    };
    let mut list: Vec<String> = Vec::new();
    for (_, (ty, data)) in key.values() {
        if ty == REG_SZ || ty == REG_EXPAND_SZ {
            boot::add_known(&mut list, &utf16_value(&data));
        }
    }
    let mut made = 0usize;
    let (mut t_open, mut t_sec, mut t_imp) = (
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
    );
    for (machine, native) in machines() {
        let (dir, sysdir) = if native {
            ("\\KnownDlls", dir_of(GetSystemDirectoryW))
        } else if machine == 0x14c {
            ("\\KnownDlls32", dir_of(GetSystemWow64DirectoryW))
        } else if machine == 0x1c4 {
            ("\\KnownDllsArm32", None)
        } else {
            continue;
        };
        let Some(sysdir) = sysdir else { continue };
        let dname = w(dir);
        let udir = ustr(&dname);
        let a = attr(&udir, OBJ_PERMANENT, 0);
        let mut root: H = 0;
        // SAFETY: root is a valid out handle; a's UNICODE_STRING borrows dname, alive across the call.
        if unsafe { NtCreateDirectoryObject(&mut root, DIRECTORY_ALL_ACCESS, &a) } < 0 {
            continue;
        }
        let target = w(&sysdir);
        let utarget = ustr(&target);
        let lname = w("KnownDllPath");
        let ulname = ustr(&lname);
        let la = attr(&ulname, OBJ_PERMANENT, root);
        let mut link: H = 0;
        // SAFETY: link is a valid out handle; la and utarget borrow lname and target, alive across
        // the call; root is the directory just created.
        if unsafe { NtCreateSymbolicLinkObject(&mut link, SYMBOLIC_LINK_ALL_ACCESS, &la, &utarget) }
            >= 0
        {
            // SAFETY: link is a handle this function opened and owns; it is not used after this close.
            unsafe { NtClose(link) };
        }
        let mut i = 0;
        while i < list.len() {
            let name = list[i].clone();
            i += 1;
            let ts = Instant::now();
            let Some(file) = open_dll(&sysdir, &name) else {
                continue;
            };
            t_open += ts.elapsed();
            let ts = Instant::now();
            let n = w(&name);
            let un = ustr(&n);
            let sa = attr(&un, OBJ_CASE_INSENSITIVE | OBJ_PERMANENT, root);
            let mut section: H = 0;
            let size = 0i64;
            // SAFETY: section is a valid out handle; sa borrows n, size is a readable i64, and file is the
            // file handle open_dll returned; all alive across the call.
            let st = unsafe {
                NtCreateSection(
                    &mut section,
                    0x000f_0000 | 0x1 | 0x4 | 0x8,
                    &sa,
                    &size,
                    0x20,        // PAGE_EXECUTE_READ
                    0x0100_0000, // SEC_IMAGE
                    file,
                )
            };
            t_sec += ts.elapsed();
            if st < 0 {
                // SAFETY: file is a handle this function opened and owns; it is not used after this close.
                unsafe { NtClose(file) };
                continue;
            }
            made += 1;
            if native {
                let ts = Instant::now();
                for imp in imports_of_file(file).unwrap_or_default() {
                    boot::add_known(&mut list, &imp);
                }
                t_imp += ts.elapsed();
            }
            // SAFETY: file was opened in this iteration and is owned here; closed once, after
            // imports_of_file finished with it.
            unsafe { NtClose(file) };
            // SAFETY: section was created in this iteration and is owned here; the permanent object
            // stays in the directory after its handle is closed.
            unsafe { NtClose(section) };
        }
        // SAFETY: root is a handle this function opened and owns; it is not used after this close.
        // The directory is permanent, so its sections stay.
        unsafe { NtClose(root) };
    }
    crate::trace!(
        "known_dlls",
        "{made} sections for {} names in {:?} (open {t_open:?}, sections {t_sec:?}, imports {t_imp:?})",
        list.len(),
        t0.elapsed()
    );
}

// ---------- the early desktop ----------

/// Start `explorer.exe /desktop` for the default desktop (what win32u starts when the app
/// first needs the desktop window) with the environment ntdll gives processes after boot.
/// Returns (process, its input-idle event), or None when the engine's protocol is not the
/// pinned one (then the app starts the desktop itself, as before).
fn start_desktop(volatile: &[(&'static str, String)]) -> Option<(H, H)> {
    if !crate::devwin::protocol_pinned() {
        crate::trace!(
            "start_desktop",
            "engine protocol not pinned: no early desktop"
        );
        return None;
    }
    let own: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| k != "VMMATE_BOOT_DESKTOP")
        .collect();
    let block = env_block(boot::child_env(&own, volatile).into_iter());
    let app = wz("C:\\windows\\system32\\explorer.exe");
    let mut line = wz("\"C:\\windows\\system32\\explorer.exe\" /desktop");
    let dir = wz("C:\\windows\\system32\\");
    let mut si = StartupInfoW::new();
    let mut pi = ProcessInformation::default();
    // SAFETY: app, line and dir are NUL-terminated (wz), line is mutable; block is a UTF-16
    // environment block ending in two NULs (env_block); si (cb set) and pi are valid; all
    // outlive the call.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            CREATE_UNICODE_ENVIRONMENT,
            block.as_ptr() as *mut c_void,
            dir.as_ptr(),
            &mut si,
            &mut pi,
        )
    };
    if ok == 0 {
        crate::err!(
            "start_desktop",
            "cannot start explorer.exe: {}",
            last_error()
        );
        return None;
    }
    // SAFETY: pi.thread was just returned by CreateProcessW and is owned here; closed once.
    unsafe { CloseHandle(pi.thread) };
    match crate::devwin::process_idle_event(pi.process) {
        Some(idle) => {
            crate::trace!("start_desktop", "explorer.exe /desktop pid {:04x}", pi.pid);
            Some((pi.process, idle))
        }
        None => {
            // Not a GUI image (no idle event): nothing to wait for; the app's own request
            // finds the window once it exists, or starts a desktop process as before.
            crate::err!(
                "start_desktop",
                "no input-idle event for the desktop process"
            );
            // SAFETY: pi.process is owned here and not returned on this path; closed once.
            unsafe { CloseHandle(pi.process) };
            None
        }
    }
}
