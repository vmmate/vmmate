// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/services/services.c
//   Copyright 2007 Google (Mikolaj Zalewski)
// - programs/services/rpc.c
//   Copyright 2007 Google (Mikolaj Zalewski)
// - include/wine/svcctl.idl
//   Copyright 2007 Google (Mikolaj Zalewski)
// - programs/rpcss/rpcss_main.c
//   Copyright 2001, Ove Kåven, TransGaming Technologies Inc.
//   Copyright 2002 Greg Turner
// - programs/plugplay/main.c
//   Copyright 2011 Hans Leidekker for CodeWeavers
//! The OS side: named-pipe RPC endpoints, service processes and their control pipes, the
//! job that reports their exits, the registry (through ntdll only: no advapi32/sechost/
//! rpcrt4 in this process), and the boot handshake with wineboot and wineserver.
//!
//! Only kernel32 and ntdll are imported. Every pipe is overlapped so waits can time out;
//! each client connection is served by its own small thread (calls like StartService and
//! plugplay's get_event block for a long time, so one thread per client is what keeps the
//! others moving, as in Wine's rpcrt4 server).

#![allow(
    non_snake_case,
    clippy::upper_case_acronyms,
    reason = "Win32 API names and structures keep their SDK spelling"
)]

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::config;
use crate::ndr::{self, w};
use crate::pdu::{self, CallInfo, IfaceId, Reply};
use crate::plugplay::{self, PlugPlay};
use crate::rpcss::{self, Rpcss};
use crate::scm::{self, Host, ProcId, Scm, Service, Timeouts, W};
use crate::svcctl;

pub(crate) type H = isize;

#[repr(C)]
#[derive(Default)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: H,
}

#[repr(C)]
#[derive(Default)]
struct ProcessInformation {
    process: H,
    thread: H,
    pid: u32,
    tid: u32,
}

/// STARTUPINFOEXW: STARTUPINFOW and a process/thread attribute list.
#[repr(C)]
struct StartupInfoExW {
    si: StartupInfoW,
    attrs: *mut c_void,
}

const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
/// ProcThreadAttributeMachineType (25) | PROC_THREAD_ATTRIBUTE_INPUT.
const PROC_THREAD_ATTRIBUTE_MACHINE_TYPE: usize = 0x0002_0019;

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

#[repr(C)]
pub(crate) struct UnicodeString {
    pub len: u16,
    pub max: u16,
    pub buf: *const u16,
}

#[repr(C)]
pub(crate) struct ObjectAttributes {
    pub len: u32,
    pub root: H,
    pub name: *const UnicodeString,
    pub attributes: u32,
    pub sd: *mut c_void,
    pub qos: *mut c_void,
}

#[repr(C)]
#[derive(Default)]
struct BasicLimit {
    per_process_user_time: i64,
    per_job_user_time: i64,
    limit_flags: u32,
    min_ws: usize,
    max_ws: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct ExtendedLimit {
    basic: BasicLimit,
    io: [u64; 6],
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory: usize,
    peak_job_memory: usize,
}

#[repr(C)]
struct CompletionPortInfo {
    key: *mut c_void,
    port: H,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        instances: u32,
        out_size: u32,
        in_size: u32,
        timeout: u32,
        sa: *mut c_void,
    ) -> H;
    fn ConnectNamedPipe(h: H, ov: *mut Overlapped) -> i32;
    fn DisconnectNamedPipe(h: H) -> i32;
    fn GetNamedPipeClientProcessId(h: H, pid: *mut u32) -> i32;
    fn PeekNamedPipe(
        h: H,
        buf: *mut c_void,
        size: u32,
        read: *mut u32,
        avail: *mut u32,
        left: *mut u32,
    ) -> i32;
    fn ReadFile(h: H, buf: *mut c_void, n: u32, read: *mut u32, ov: *mut Overlapped) -> i32;
    fn WriteFile(h: H, buf: *const c_void, n: u32, written: *mut u32, ov: *mut Overlapped) -> i32;
    fn GetOverlappedResult(h: H, ov: *mut Overlapped, n: *mut u32, wait: i32) -> i32;
    fn CancelIo(h: H) -> i32;
    fn CloseHandle(h: H) -> i32;
    fn CreateEventW(sa: *mut c_void, manual: i32, initial: i32, name: *const u16) -> H;
    fn SetEvent(h: H) -> i32;
    fn ResetEvent(h: H) -> i32;
    fn WaitForSingleObject(h: H, ms: u32) -> u32;
    fn WaitForMultipleObjects(n: u32, hs: *const H, all: i32, ms: u32) -> u32;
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
    fn InitializeProcThreadAttributeList(
        list: *mut c_void,
        count: u32,
        flags: u32,
        size: *mut usize,
    ) -> i32;
    fn UpdateProcThreadAttribute(
        list: *mut c_void,
        flags: u32,
        attr: usize,
        value: *const c_void,
        size: usize,
        prev: *mut c_void,
        ret: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(list: *mut c_void);
    fn TerminateProcess(h: H, code: u32) -> i32;
    fn GetCurrentProcessId() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn CreateJobObjectW(sa: *mut c_void, name: *const u16) -> H;
    fn SetInformationJobObject(job: H, class: u32, info: *const c_void, len: u32) -> i32;
    fn AssignProcessToJobObject(job: H, process: H) -> i32;
    fn CreateIoCompletionPort(file: H, port: H, key: usize, threads: u32) -> H;
    fn GetQueuedCompletionStatus(
        port: H,
        bytes: *mut u32,
        key: *mut usize,
        ov: *mut *mut Overlapped,
        ms: u32,
    ) -> i32;
    fn PostQueuedCompletionStatus(port: H, bytes: u32, key: usize, ov: *mut Overlapped) -> i32;
    fn ExpandEnvironmentStringsW(src: *const u16, dst: *mut u16, size: u32) -> u32;
    fn GetSystemDirectoryW(buf: *mut u16, size: u32) -> u32;
    fn GetSystemWow64DirectoryW(buf: *mut u16, size: u32) -> u32;
    fn GetBinaryTypeW(path: *const u16, ty: *mut u32) -> i32;
    fn GetModuleHandleW(name: *const u16) -> H;
    fn GetProcAddress(module: H, name: *const u8) -> *const c_void;
    fn GetLastError() -> u32;
    fn QueryPerformanceCounter(c: *mut i64) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtOpenKey(key: *mut H, access: u32, attr: *const ObjectAttributes) -> i32;
    fn NtCreateKey(
        key: *mut H,
        access: u32,
        attr: *const ObjectAttributes,
        title: u32,
        class: *const UnicodeString,
        options: u32,
        disposition: *mut u32,
    ) -> i32;
    fn NtEnumerateKey(
        key: H,
        index: u32,
        class: u32,
        info: *mut c_void,
        len: u32,
        result: *mut u32,
    ) -> i32;
    fn NtQueryValueKey(
        key: H,
        name: *const UnicodeString,
        class: u32,
        info: *mut c_void,
        len: u32,
        result: *mut u32,
    ) -> i32;
    fn NtSetValueKey(
        key: H,
        name: *const UnicodeString,
        title: u32,
        ty: u32,
        data: *const c_void,
        len: u32,
    ) -> i32;
    fn NtEnumerateValueKey(
        key: H,
        index: u32,
        class: u32,
        info: *mut c_void,
        len: u32,
        result: *mut u32,
    ) -> i32;
    fn NtDeleteKey(key: H) -> i32;
    fn NtDeleteValueKey(key: H, name: *const UnicodeString) -> i32;
    fn NtClose(h: H) -> i32;
    fn NtSetInformationProcess(h: H, class: u32, info: *mut c_void, len: u32) -> i32;
}

const INVALID: H = -1;
const INFINITE: u32 = u32::MAX;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 0x102;
const ERROR_IO_PENDING: u32 = 997;
const ERROR_PIPE_CONNECTED: u32 = 535;
const ERROR_MORE_DATA: u32 = 234;
const PIPE_ACCESS_DUPLEX: u32 = 3;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const PIPE_TYPE_MESSAGE: u32 = 4;
const PIPE_READMODE_MESSAGE: u32 = 2;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
const DETACHED_PROCESS: u32 = 0x8;
pub(crate) const OBJ_CASE_INSENSITIVE: u32 = 0x40;
pub(crate) const KEY_ALL_ACCESS: u32 = 0xf003f;
pub(crate) const KEY_READ: u32 = 0x20019;
pub(crate) const REG_OPTION_VOLATILE: u32 = 1;
const SERVICE_PROTOCOL_MAGIC: u32 = 0x5749_4e45;
/// Wine-specific NtSetInformationProcess class: become a system process (wineserver does
/// not wait for it) and get the shutdown event.
const PROCESS_WINE_MAKE_PROCESS_SYSTEM: u32 = 1000;
// winnt.h (4 is JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO, whose value is 0, not a process id)
const JOB_OBJECT_MSG_EXIT_PROCESS: u32 = 7;
const JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS: u32 = 8;
const STACK: usize = 256 << 10;

pub(crate) fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn z(s: &[u16]) -> Vec<u16> {
    s.iter().copied().chain([0]).collect()
}

pub(crate) fn last_error() -> u32 {
    // SAFETY: GetLastError takes no arguments; it reads this thread's last error.
    unsafe { GetLastError() }
}

pub fn ids() -> (u32, u32) {
    // SAFETY: both take no arguments and only return ids.
    unsafe { (GetCurrentProcessId(), GetCurrentThreadId()) }
}

pub(crate) fn spawn_thread(f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().stack_size(STACK).spawn(f) {
        crate::err!("spawn_thread", "cannot create a thread: {e}");
    }
}

// ---------- log sink ----------

type DbgWrite = unsafe extern "system" fn(*const u8, u32) -> i32;
static DBG_WRITE: OnceLock<Option<DbgWrite>> = OnceLock::new();

fn sink(s: &str) {
    match DBG_WRITE.get().copied().flatten() {
        // Wine's own debug output: the unix stderr, exactly where Wine's traces go.
        // SAFETY: f is ntdll's __wine_dbg_write (int (const char *, unsigned int)); s.as_ptr() is
        // valid for s.len() bytes, the length passed.
        Some(f) => unsafe {
            f(s.as_ptr(), s.len() as u32);
        },
        None => eprint!("{s}"),
    }
}

pub(crate) fn init_log() {
    // SAFETY: both names are NUL-terminated (wz, a C string literal); ntdll stays loaded; a non-null
    // __wine_dbg_write has DbgWrite's C signature.
    let f = unsafe {
        let ntdll = GetModuleHandleW(wz("ntdll.dll").as_ptr());
        let p = GetProcAddress(ntdll, c"__wine_dbg_write".as_ptr().cast());
        (!p.is_null()).then(|| std::mem::transmute::<*const c_void, DbgWrite>(p))
    };
    let _ = DBG_WRITE.set(f);
    crate::log::init(std::env::var("WINEDEBUG").ok().as_deref(), sink);
}

// ---------- registry (ntdll) ----------

pub(crate) struct Key(pub H);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: self.0 is the key handle this Key owns (opened by NtOpenKey/NtCreateKey or handed
        // over by the caller); it is closed exactly once, here.
        unsafe {
            NtClose(self.0);
        }
    }
}

pub(crate) fn ustr(s: &[u16]) -> UnicodeString {
    UnicodeString {
        len: (s.len() * 2) as u16,
        max: (s.len() * 2) as u16,
        buf: s.as_ptr(),
    }
}

impl Key {
    /// Open (or create) `path`, absolute (`\Registry\...`) or relative to `root`.
    pub(crate) fn open(
        root: Option<&Key>,
        path: &[u16],
        access: u32,
        create: Option<u32>,
    ) -> Option<Key> {
        let name = ustr(path);
        let attr = ObjectAttributes {
            len: std::mem::size_of::<ObjectAttributes>() as u32,
            root: root.map_or(0, |k| k.0),
            name: &name,
            attributes: OBJ_CASE_INSENSITIVE,
            sd: std::ptr::null_mut(),
            qos: std::ptr::null_mut(),
        };
        let mut h: H = 0;
        // SAFETY: h is a valid out handle; attr points at name, a UNICODE_STRING borrowing path, and
        // an optional open root key; all alive across the call.
        let st = unsafe {
            match create {
                Some(options) => NtCreateKey(
                    &mut h,
                    access,
                    &attr,
                    0,
                    std::ptr::null(),
                    options,
                    std::ptr::null_mut(),
                ),
                None => NtOpenKey(&mut h, access, &attr),
            }
        };
        (st >= 0).then_some(Key(h))
    }

    pub(crate) fn get(&self, name: &str) -> Option<config::Value> {
        let n: Vec<u16> = name.encode_utf16().collect();
        let un = ustr(&n);
        let mut buf = vec![0u8; 512];
        loop {
            let mut len = 0u32;
            // SAFETY: self.0 is an open key; un borrows n; buf is buf.len() writable bytes, the length
            // passed; len is a valid out value.
            let st = unsafe {
                NtQueryValueKey(
                    self.0,
                    &un,
                    2,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut len,
                )
            };
            // STATUS_BUFFER_OVERFLOW / STATUS_BUFFER_TOO_SMALL
            if (st as u32 == 0x8000_0005 || st as u32 == 0xc000_0023)
                && (len as usize) > buf.len()
                && len < (1 << 20)
            {
                buf.resize(len as usize, 0);
                continue;
            }
            if st < 0 {
                return None;
            }
            // KEY_VALUE_PARTIAL_INFORMATION { TitleIndex, Type, DataLength, Data[] }
            let ty = u32::from_le_bytes(buf[4..8].try_into().unwrap());
            let n = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
            return Some((ty, buf.get(12..12 + n)?.to_vec()));
        }
    }

    pub(crate) fn set(&self, name: &str, ty: u32, data: &[u8]) -> bool {
        let n: Vec<u16> = name.encode_utf16().collect();
        let un = ustr(&n);
        // SAFETY: self.0 is an open key; un borrows n; data is valid for data.len() bytes, the length
        // passed.
        unsafe { NtSetValueKey(self.0, &un, 0, ty, data.as_ptr().cast(), data.len() as u32) >= 0 }
    }

    /// Every value of the key: (name, (type, data)), at most 4096.
    pub(crate) fn values(&self) -> Vec<(W, config::Value)> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 1024];
        let mut i = 0u32;
        while i < 4096 {
            let mut len = 0u32;
            // KeyValueFullInformation { TitleIndex, Type, DataOffset, DataLength, NameLength,
            // Name[] }
            // SAFETY: self.0 is an open key; buf is buf.len() writable bytes, the length passed; len is a
            // valid out value.
            let st = unsafe {
                NtEnumerateValueKey(
                    self.0,
                    i,
                    1,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut len,
                )
            };
            if (st as u32 == 0x8000_0005 || st as u32 == 0xc000_0023)
                && (len as usize) > buf.len()
                && len < (1 << 20)
            {
                buf.resize(len as usize, 0);
                continue;
            }
            if st < 0 {
                break;
            }
            let rd = |o: usize| u32::from_le_bytes(buf[o..o + 4].try_into().unwrap()) as usize;
            let (ty, off, n, nl) = (rd(4) as u32, rd(8), rd(12), rd(16));
            let name: W = buf
                .get(20..20 + nl)
                .unwrap_or_default()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let data = buf.get(off..off + n).unwrap_or_default().to_vec();
            out.push((name, (ty, data)));
            i += 1;
        }
        out
    }

    fn delete_value(&self, name: &str) {
        let n: Vec<u16> = name.encode_utf16().collect();
        let un = ustr(&n);
        // SAFETY: self.0 is an open key; un borrows n, alive across the call.
        unsafe {
            NtDeleteValueKey(self.0, &un);
        }
    }

    pub(crate) fn subkeys(&self) -> Vec<W> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 1024];
        for i in 0.. {
            let mut len = 0u32;
            // KeyBasicInformation { LastWriteTime, TitleIndex, NameLength, Name[] }
            // SAFETY: self.0 is an open key; buf is buf.len() writable bytes, the length passed; len is a
            // valid out value.
            let st = unsafe {
                NtEnumerateKey(
                    self.0,
                    i,
                    0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut len,
                )
            };
            if st < 0 {
                break;
            }
            let n = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
            let Some(name) = buf.get(16..16 + n) else {
                break;
            };
            out.push(
                name.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect(),
            );
        }
        out
    }

    /// Delete this key and everything below it.
    fn delete_tree(self) {
        for sub in self.subkeys() {
            if let Some(k) = Key::open(Some(&self), &sub, KEY_ALL_ACCESS, None) {
                k.delete_tree();
            }
        }
        // SAFETY: self.0 is an open key owned by self; Drop closes the handle afterwards.
        unsafe {
            NtDeleteKey(self.0);
        }
    }
}

const SERVICES_KEY: &str = "\\Registry\\Machine\\System\\CurrentControlSet\\Services";
const CONTROL_KEY: &str = "\\Registry\\Machine\\System\\CurrentControlSet\\Control";

/// A driver ImagePath as a DOS path: `\??\C:\...` loses its prefix, `\SystemRoot\...`
/// and a relative `system32\drivers\x.sys` are taken from the Windows directory
/// (%SystemRoot%), as the kernel resolves them.
fn dos_path(p: &[u16]) -> std::path::PathBuf {
    use std::os::windows::ffi::OsStringExt;
    let s = String::from_utf16_lossy(p);
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\windows".into());
    let lower = s.to_ascii_lowercase();
    let out = if let Some(rest) = s.strip_prefix("\\??\\") {
        rest.to_string()
    } else if lower.starts_with("\\systemroot\\") {
        format!("{root}{}", &s["\\systemroot".len()..])
    } else if s.as_bytes().get(1) == Some(&b':') || s.starts_with("\\\\") {
        s
    } else {
        format!("{root}\\{}", s.trim_start_matches('\\'))
    };
    std::ffi::OsString::from_wide(&out.encode_utf16().collect::<Vec<_>>()).into()
}

pub(crate) fn expand(s: &[u16]) -> W {
    let src = z(s);
    // SAFETY: src is NUL-terminated (z); a null destination with size 0 asks for the size.
    let n = unsafe { ExpandEnvironmentStringsW(src.as_ptr(), std::ptr::null_mut(), 0) };
    if n == 0 {
        return s.to_vec();
    }
    let mut out = vec![0u16; n as usize];
    // SAFETY: src is NUL-terminated; out has n writable u16s and n is passed as its size.
    let n = unsafe { ExpandEnvironmentStringsW(src.as_ptr(), out.as_mut_ptr(), n) };
    out.truncate((n as usize).saturating_sub(1));
    out
}

fn load_services() -> Vec<Service> {
    let Some(root) = Key::open(None, &w(SERVICES_KEY), KEY_READ, None) else {
        crate::err!("load_services", "cannot open the Services key");
        return vec![];
    };
    let mut out = Vec::new();
    for name in root.subkeys() {
        let Some(k) = Key::open(Some(&root), &name, KEY_READ, None) else {
            continue;
        };
        match config::load(name.clone(), &|v| k.get(v), &expand) {
            Ok(Some(s)) => out.push(s),
            Ok(None) => {}
            Err(e) => crate::err!("load_services", "service {}: {e}, skipped", ndr::s(&name)),
        }
    }
    out
}

/// Services that own a root-enumerated device (`Enum\ROOT\<device>\<instance>`'s
/// `Service`): Wine's autostart starts them whatever their start type.
fn root_pnp_services() -> Vec<W> {
    let mut out = Vec::new();
    let Some(root) = Key::open(
        None,
        &w("\\Registry\\Machine\\System\\CurrentControlSet\\Enum\\ROOT"),
        KEY_READ,
        None,
    ) else {
        return out;
    };
    for dev in root.subkeys() {
        let Some(d) = Key::open(Some(&root), &dev, KEY_READ, None) else {
            continue;
        };
        for inst in d.subkeys() {
            if let Some(i) = Key::open(Some(&d), &inst, KEY_READ, None)
                && let Some((config::REG_SZ, data)) = i.get("Service")
            {
                let s: W = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .take_while(|&c| c != 0)
                    .collect();
                if !s.is_empty() {
                    out.push(s);
                }
            }
        }
    }
    out
}

fn timeouts() -> Timeouts {
    let mut t = Timeouts::default();
    if let Some(k) = Key::open(None, &w(CONTROL_KEY), KEY_READ, None) {
        if let Some(v) = config::ms_value(k.get("ServicesPipeTimeout")) {
            t.pipe_ms = v;
        }
        if let Some(v) = config::ms_value(k.get("WaitToKillServiceTimeout")) {
            t.kill_ms = v;
        }
        if let Some((config::REG_DWORD, d)) = k.get("AutoStartDelay")
            && d.len() == 4
        {
            t.autostart_delay_ms = u32::from_le_bytes(d.try_into().unwrap());
        }
    }
    t
}

// ---------- service processes ----------

struct Proc {
    pid: u32,
    process: H,
    pipe: H,
    event: H,
    /// Serializes control messages; true once the service connected its pipe.
    connected: Mutex<bool>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        // SAFETY: the three handles are owned by this Proc (created in spawn) and closed once, when
        // the last Arc goes.
        unsafe {
            CloseHandle(self.process);
            CloseHandle(self.pipe);
            CloseHandle(self.event);
        }
    }
}

// SAFETY: Proc's raw handles are owned by it and usable from any thread (kernel objects
// have no thread affinity); its only mutable state is behind a Mutex.
unsafe impl Send for Proc {}
// SAFETY: shared use only calls thread-safe kernel functions on the handles; control
// messages are serialized by the `connected` mutex.
unsafe impl Sync for Proc {}

pub struct WinHost {
    procs: Mutex<BTreeMap<ProcId, Arc<Proc>>>,
    job: H,
    service_current: Mutex<(Option<Key>, u32)>,
    pipe_ms: AtomicU32,
    pid: u32,
}

// SAFETY: the job handle has no thread affinity; the other state is atomics and mutexes.
unsafe impl Send for WinHost {}
// SAFETY: shared access goes through the mutexes and atomics; the job handle is only
// passed to thread-safe kernel calls.
unsafe impl Sync for WinHost {}

impl WinHost {
    fn slot(&self, p: ProcId) -> Option<Arc<Proc>> {
        self.procs.lock().unwrap().get(&p).cloned()
    }

    fn proc_by_pid(&self, pid: u32) -> Option<ProcId> {
        self.procs
            .lock()
            .unwrap()
            .iter()
            .find(|(_, s)| s.pid == pid)
            .map(|(&p, _)| p)
    }

    /// Wine's service_get_pipe_name: the next number, published in ServiceCurrent's
    /// default value for the service process to find its control pipe.
    fn next_pipe(&self) -> W {
        let mut sc = self.service_current.lock().unwrap();
        let mut n = sc.1;
        if let Some(k) = &sc.0 {
            if let Some((config::REG_DWORD, d)) = k.get("")
                && d.len() == 4
            {
                n = n.max(u32::from_le_bytes(d.try_into().unwrap()).wrapping_add(1));
            }
            k.set("", config::REG_DWORD, &n.to_le_bytes());
        }
        sc.1 = n.wrapping_add(1);
        w(&format!("\\\\.\\pipe\\net\\NtControlPipe{n}"))
    }

    /// Wait for an overlapped operation, at most `ms`; cancels it on timeout.
    fn wait_io(h: H, ov: &mut Overlapped, ms: u32, also: H) -> Option<u32> {
        let handles = [ov.event, also];
        let n = if also != 0 { 2 } else { 1 };
        // SAFETY: handles holds n (1 or 2) live handles and outlives the call.
        let r = unsafe { WaitForMultipleObjects(n, handles.as_ptr(), 0, ms) };
        let mut done = 0u32;
        if r != WAIT_OBJECT_0 {
            // SAFETY: h has an operation in flight on ov; CancelIo cancels it and the waiting
            // GetOverlappedResult returns only once it completed, so ov is not used after this returns.
            unsafe {
                CancelIo(h);
                GetOverlappedResult(h, ov, &mut done, 1);
            }
            return None;
        }
        // SAFETY: ov's event is signalled, so the operation on h completed; done is a valid out value.
        (unsafe { GetOverlappedResult(h, ov, &mut done, 0) } != 0).then_some(done)
    }

    fn send(&self, p: &Proc, msg: &[u8]) -> Result<u32, u32> {
        let ms = self.pipe_ms.load(Ordering::Relaxed);
        let mut ov = Overlapped {
            event: p.event,
            ..Default::default()
        };
        // SAFETY: p.event is a manual-reset event handle owned by p; ResetEvent takes no pointers.
        unsafe { ResetEvent(p.event) };
        let mut n = 0u32;
        // SAFETY: msg and ov live until this function returns, and wait_io completes or cancels
        // a pending write (waiting for it) before that.
        let ok = unsafe {
            WriteFile(
                p.pipe,
                msg.as_ptr().cast(),
                msg.len() as u32,
                &mut n,
                &mut ov,
            )
        };
        if ok == 0 {
            if last_error() != ERROR_IO_PENDING {
                return Err(last_error());
            }
            n = Self::wait_io(p.pipe, &mut ov, ms, 0).ok_or(scm::ERROR_SERVICE_REQUEST_TIMEOUT)?;
        }
        if n as usize != msg.len() {
            return Err(1117); // ERROR_IO_DEVICE
        }
        let mut reply = [0u8; 4];
        let mut ov = Overlapped {
            event: p.event,
            ..Default::default()
        };
        // SAFETY: p.event is a manual-reset event handle owned by p; ResetEvent takes no pointers.
        unsafe { ResetEvent(p.event) };
        // SAFETY: reply (4 bytes, the length passed) and ov live until this function returns; wait_io
        // completes or cancels a pending read (waiting for it) before that.
        let ok = unsafe { ReadFile(p.pipe, reply.as_mut_ptr().cast(), 4, &mut n, &mut ov) };
        if ok == 0 {
            if last_error() != ERROR_IO_PENDING {
                return Err(last_error());
            }
            n = Self::wait_io(p.pipe, &mut ov, ms, 0).ok_or(scm::ERROR_SERVICE_REQUEST_TIMEOUT)?;
        }
        if n != 4 {
            return Err(1117);
        }
        Ok(u32::from_le_bytes(reply))
    }
}

impl Host for WinHost {
    fn spawn(
        &self,
        proc: ProcId,
        image: &[u16],
        interactive: bool,
        machine: u16,
    ) -> Result<u32, u32> {
        let name = z(&self.next_pipe());
        // SAFETY: name is NUL-terminated (z) and alive across the call; no security attributes.
        let pipe = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                0, // byte mode, blocking
                1,
                256,
                256,
                10_000,
                std::ptr::null_mut(),
            )
        };
        if pipe == INVALID {
            return Err(last_error());
        }
        let mut desktop = wz("__wineservice_winstation\\Default");
        let si = StartupInfoW {
            cb: std::mem::size_of::<StartupInfoW>() as u32,
            reserved: std::ptr::null_mut(),
            desktop: if interactive {
                std::ptr::null_mut()
            } else {
                desktop.as_mut_ptr()
            },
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
        };
        let mut pi = ProcessInformation::default();
        let mut cmd = z(image);
        // machine != 0: STARTUPINFOEXW with PROC_THREAD_ATTRIBUTE_MACHINE_TYPE (an ARM64X
        // image started as an x64 process). `machine` and the list outlive the call.
        let mut six = StartupInfoExW {
            si,
            attrs: std::ptr::null_mut(),
        };
        let mut list: Vec<u64> = Vec::new();
        let mut flags = CREATE_UNICODE_ENVIRONMENT | DETACHED_PROCESS;
        if machine != 0 {
            let mut size = 0usize;
            // SAFETY: a null list with 1 attribute only asks for the size, written to size.
            unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
            list = vec![0u64; size.div_ceil(8).max(1)];
            let l = list.as_mut_ptr().cast::<c_void>();
            // SAFETY: l points at list, at least `size` bytes (rounded up to u64s, so aligned), as the
            // sizing call above asked for.
            let inited = unsafe { InitializeProcThreadAttributeList(l, 1, 0, &mut size) } != 0;
            // SAFETY: l is the list initialised just above; the value points at `machine`, a u16 parameter
            // alive until CreateProcessW is done, and its size is passed.
            let ok = inited
                && unsafe {
                    UpdateProcThreadAttribute(
                        l,
                        0,
                        PROC_THREAD_ATTRIBUTE_MACHINE_TYPE,
                        (&raw const machine).cast(),
                        std::mem::size_of::<u16>(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    ) != 0
                };
            if !ok {
                let e = last_error();
                // SAFETY: l was initialised above (deleted only then); pipe is the pipe handle created above
                // and owned here; each released once.
                unsafe {
                    if inited {
                        DeleteProcThreadAttributeList(l);
                    }
                    CloseHandle(pipe);
                }
                return Err(e);
            }
            six.attrs = l;
            six.si.cb = std::mem::size_of::<StartupInfoExW>() as u32;
            flags |= EXTENDED_STARTUPINFO_PRESENT;
        }
        // SAFETY: cmd is a mutable NUL-terminated command line; six is a STARTUPINFOEXW whose cb
        // matches the flags (the attribute list, `machine` and `desktop` outlive the call); pi is a
        // valid out structure.
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                cmd.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                flags,
                std::ptr::null_mut(),
                std::ptr::null(),
                (&raw mut six).cast(),
                &mut pi,
            )
        };
        let e = last_error();
        if !six.attrs.is_null() {
            // SAFETY: six.attrs is the list initialised above, deleted once before `list` is freed.
            unsafe { DeleteProcThreadAttributeList(six.attrs) };
        }
        drop(list);
        if ok == 0 {
            // SAFETY: pipe was created above and is owned here; it is not stored on this path.
            unsafe { CloseHandle(pipe) };
            return Err(e);
        }
        // SAFETY: self.job is the service job and pi.process the new process; pi.thread is owned here
        // and closed once.
        unsafe {
            if AssignProcessToJobObject(self.job, pi.process) == 0 {
                crate::err!("spawn", "could not add process {} to the job", pi.pid);
            }
            CloseHandle(pi.thread);
        }
        // SAFETY: no security attributes and no name; a manual-reset, initially clear event.
        let event = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        crate::trace!(
            "spawn",
            "{} pid {:04x} machine {machine:#x} pipe {}",
            ndr::s(image),
            pi.pid,
            ndr::s(&name[..name.len() - 1])
        );
        self.procs.lock().unwrap().insert(
            proc,
            Arc::new(Proc {
                pid: pi.pid,
                process: pi.process,
                pipe,
                event,
                connected: Mutex::new(false),
            }),
        );
        Ok(pi.pid)
    }

    fn control(&self, proc: ProcId, name: &[u16], control: u32, data: &[u8]) -> Result<u32, u32> {
        let p = self.slot(proc).ok_or(scm::ERROR_SERVICE_REQUEST_TIMEOUT)?;
        let mut connected = p.connected.lock().unwrap();
        if !*connected {
            let mut ov = Overlapped {
                event: p.event,
                ..Default::default()
            };
            // SAFETY: p.event is a manual-reset event handle owned by p; ResetEvent takes no pointers.
            unsafe { ResetEvent(p.event) };
            // SAFETY: ov lives until this block ends; wait_io completes or cancels a pending connect
            // (waiting for it) before that.
            if unsafe { ConnectNamedPipe(p.pipe, &mut ov) } == 0 {
                match last_error() {
                    ERROR_PIPE_CONNECTED => {}
                    ERROR_IO_PENDING => {
                        let ms = self.pipe_ms.load(Ordering::Relaxed);
                        if Self::wait_io(p.pipe, &mut ov, ms, p.process).is_none() {
                            crate::err!(
                                "control",
                                "service process {:04x} did not connect its control pipe",
                                p.pid
                            );
                            return Err(scm::ERROR_SERVICE_REQUEST_TIMEOUT);
                        }
                    }
                    e => {
                        crate::err!("control", "control pipe connect failed: {e}");
                        return Err(scm::ERROR_SERVICE_REQUEST_TIMEOUT);
                    }
                }
            }
            *connected = true;
        }
        // service_start_info: magic, total size, name size (chars), control, name, data
        let total = 16 + 2 * (name.len() + 1) + data.len();
        let mut msg = Vec::with_capacity(total);
        for v in [
            SERVICE_PROTOCOL_MAGIC,
            total as u32,
            name.len() as u32 + 1,
            control,
        ] {
            msg.extend_from_slice(&v.to_le_bytes());
        }
        for c in name.iter().chain(&[0]) {
            msg.extend_from_slice(&c.to_le_bytes());
        }
        msg.extend_from_slice(data);
        let r = self.send(&p, &msg);
        crate::trace!(
            "control",
            "pid {:04x} {} {control:#x} -> {r:?}",
            p.pid,
            ndr::s(name)
        );
        r
    }

    fn alive(&self, proc: ProcId) -> bool {
        self.slot(proc)
            // SAFETY: p.process is a process handle owned by the Arc<Proc> p; a 0 ms wait only queries it.
            .is_some_and(|p| unsafe { WaitForSingleObject(p.process, 0) } == WAIT_TIMEOUT)
    }

    fn terminate(&self, proc: ProcId) {
        if let Some(p) = self.slot(proc) {
            // SAFETY: p.process is a process handle owned by the Arc<Proc> p, alive across the call.
            unsafe {
                TerminateProcess(p.process, 0);
            }
        }
    }

    fn terminate_after(&self, proc: ProcId, ms: u32) {
        if let Some(p) = self.slot(proc) {
            // SAFETY: the closure owns an Arc<Proc>, so p.process stays open for both calls.
            spawn_thread(move || unsafe {
                if WaitForSingleObject(p.process, ms) == WAIT_TIMEOUT {
                    crate::trace!(
                        "terminate_after",
                        "pid {:04x} still running, terminating",
                        p.pid
                    );
                    TerminateProcess(p.process, 0);
                }
            });
        }
    }

    fn forget(&self, proc: ProcId) {
        self.procs.lock().unwrap().remove(&proc);
    }

    fn save(&self, svc: &Service) -> u32 {
        let Some(root) = Key::open(None, &w(SERVICES_KEY), KEY_ALL_ACCESS, None) else {
            return 1; // ERROR_INVALID_FUNCTION
        };
        let Some(k) = Key::open(Some(&root), &svc.name, KEY_ALL_ACCESS, Some(0)) else {
            return 5; // ERROR_ACCESS_DENIED
        };
        for (name, value) in config::save(svc) {
            match value {
                Some((ty, data)) => {
                    if !k.set(name, ty, &data) {
                        return 5;
                    }
                }
                None => k.delete_value(name),
            }
        }
        0
    }

    fn delete(&self, name: &[u16]) {
        if let Some(root) = Key::open(None, &w(SERVICES_KEY), KEY_ALL_ACCESS, None)
            && let Some(k) = Key::open(Some(&root), name, KEY_ALL_ACCESS, None)
        {
            k.delete_tree();
        }
    }

    fn winedevice_path(&self, wow64: bool) -> W {
        let mut buf = [0u16; 260];
        // SAFETY: buf is 260 writable u16s and 260 is passed as its size.
        let n = unsafe {
            if wow64 {
                GetSystemWow64DirectoryW(buf.as_mut_ptr(), 260)
            } else {
                GetSystemDirectoryW(buf.as_mut_ptr(), 260)
            }
        } as usize;
        let mut p = buf[..n.min(260)].to_vec();
        p.extend(w("\\winedevice.exe"));
        p
    }

    fn image_is_32bit(&self, path: &[u16]) -> Option<bool> {
        let p = z(&expand(path));
        let mut ty = 0u32;
        // SAFETY: p is NUL-terminated (z) and ty is a valid out value.
        (unsafe { GetBinaryTypeW(p.as_ptr(), &mut ty) } != 0).then_some(ty == 0)
    }

    fn image_machine(&self, path: &[u16]) -> Option<u16> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(dos_path(&expand(path))).ok()?;
        let mut mz = [0u8; 64];
        f.read_exact(&mut mz).ok()?;
        if &mz[0..2] != b"MZ" {
            return None;
        }
        let lfanew = u32::from_le_bytes(mz[60..64].try_into().ok()?);
        f.seek(SeekFrom::Start(lfanew.into())).ok()?;
        let mut pe = [0u8; 6];
        f.read_exact(&mut pe).ok()?;
        (&pe[0..4] == b"PE\0\0").then(|| u16::from_le_bytes([pe[4], pe[5]]))
    }

    fn command_line(&self, path: &[u16], wow64: bool) -> W {
        let p = expand(path);
        if !wow64 {
            return p;
        }
        let mut sys = [0u16; 260];
        let mut wow = [0u16; 260];
        // SAFETY: sys and wow are 260 writable u16s each and 260 is passed as each size.
        let (ns, nw) = unsafe {
            (
                GetSystemDirectoryW(sys.as_mut_ptr(), 260) as usize,
                GetSystemWow64DirectoryW(wow.as_mut_ptr(), 260) as usize,
            )
        };
        let sys = &sys[..ns.min(260)];
        if p.len() > sys.len() && ndr::eq_icase(&p[..sys.len()], sys) {
            let mut out = wow[..nw.min(260)].to_vec();
            out.extend_from_slice(&p[sys.len()..]);
            return out;
        }
        p
    }

    fn run_async(&self, f: Box<dyn FnOnce() + Send>) {
        spawn_thread(f);
    }

    fn self_pid(&self) -> u32 {
        self.pid
    }
}

// ---------- RPC endpoints ----------

const RPCSS_IFACES: &[IfaceId] = &[rpcss::EPM, rpcss::IROT, rpcss::IRPCSS];

struct Endpoint {
    pipe: &'static str,
    name: &'static str,
    ifaces: &'static [IfaceId],
}

const ENDPOINTS: &[Endpoint] = &[
    Endpoint {
        pipe: "\\\\.\\pipe\\svcctl",
        name: "\\pipe\\svcctl",
        ifaces: &[svcctl::IFACE],
    },
    Endpoint {
        pipe: "\\\\.\\pipe\\wine_plugplay",
        name: "\\pipe\\wine_plugplay",
        ifaces: &[plugplay::IFACE],
    },
    Endpoint {
        pipe: "\\\\.\\pipe\\lrpc\\irpcss",
        name: "irpcss",
        ifaces: RPCSS_IFACES,
    },
    Endpoint {
        pipe: "\\\\.\\pipe\\lrpc\\irot",
        name: "irot",
        ifaces: RPCSS_IFACES,
    },
    Endpoint {
        pipe: "\\\\.\\pipe\\lrpc\\epmapper",
        name: "epmapper",
        ifaces: RPCSS_IFACES,
    },
    Endpoint {
        pipe: "\\\\.\\pipe\\epmapper",
        name: "\\pipe\\epmapper",
        ifaces: RPCSS_IFACES,
    },
];

struct Services {
    scm: Arc<Scm<WinHost>>,
    rpcss: Rpcss,
    pnp: PlugPlay,
    next_assoc: AtomicU32,
    /// Live connections per association group (context handles run down at zero).
    live: Mutex<BTreeMap<u32, u32>>,
}

impl Services {
    fn join(&self, assoc: u32) {
        *self.live.lock().unwrap().entry(assoc).or_default() += 1;
    }

    fn leave(&self, assoc: u32) {
        let mut l = self.live.lock().unwrap();
        let n = l.entry(assoc).or_default();
        *n = n.saturating_sub(1);
        if *n == 0 {
            l.remove(&assoc);
            drop(l);
            crate::trace!("rundown", "association {assoc:#x}");
            self.scm.rundown(assoc);
            self.rpcss.rundown(assoc);
            self.pnp.rundown(assoc);
        }
    }
}

struct EpServer<'a> {
    svc: &'a Services,
    ep: &'static Endpoint,
}

impl pdu::Server for EpServer<'_> {
    fn find(&self, id: &IfaceId) -> Option<usize> {
        self.ep
            .ifaces
            .iter()
            .position(|i| i.uuid == id.uuid && i.major == id.major && i.minor >= id.minor)
    }

    fn call(&self, iface: usize, info: CallInfo, stub: &[u8], alive: &dyn Fn() -> bool) -> Reply {
        let id = self.ep.ifaces[iface];
        if id == svcctl::IFACE {
            svcctl::call(&self.svc.scm, info.assoc, info.opnum, stub, alive)
        } else if id == plugplay::IFACE {
            self.svc.pnp.call(info.assoc, info.opnum, stub, alive)
        } else {
            self.svc.rpcss.call(&id, info.assoc, info.opnum, stub)
        }
    }

    fn new_assoc(&self) -> u32 {
        self.svc.next_assoc.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn endpoint(&self) -> &str {
        self.ep.name
    }
}

fn new_pipe(ep: &Endpoint) -> H {
    let name = wz(ep.pipe);
    // SAFETY: name is NUL-terminated (wz) and alive across the call; no security attributes.
    unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE,
            PIPE_UNLIMITED_INSTANCES,
            pdu::MAX_FRAG as u32,
            pdu::MAX_FRAG as u32,
            5000,
            std::ptr::null_mut(),
        )
    }
}

/// One listening pipe instance per endpoint, all waited on by a single thread.
fn accept_loop(svc: Arc<Services>) {
    struct Slot {
        pipe: H,
        ov: Box<Overlapped>,
        ready: bool,
    }
    let n = ENDPOINTS.len();
    let mut slots: Vec<Slot> = Vec::with_capacity(n);
    let listen = |ep: &Endpoint, slot: &mut Slot| {
        slot.pipe = new_pipe(ep);
        slot.ready = false;
        if slot.pipe == INVALID {
            crate::err!("accept_loop", "cannot create {}: {}", ep.pipe, last_error());
            return;
        }
        // SAFETY: slot.ov.event is the slot's event, created with the slot and never closed.
        unsafe { ResetEvent(slot.ov.event) };
        // SAFETY: slot.ov is boxed, so its address stays put while the connect is pending; the slot
        // keeps it until GetOverlappedResult reports the connect done.
        if unsafe { ConnectNamedPipe(slot.pipe, &mut *slot.ov) } == 0 {
            match last_error() {
                ERROR_IO_PENDING => {}
                ERROR_PIPE_CONNECTED => {
                    slot.ready = true;
                    // SAFETY: slot.ov.event is the slot's event, created with the slot and never closed.
                    unsafe { SetEvent(slot.ov.event) };
                }
                e => crate::err!("accept_loop", "listen on {}: {e}", ep.pipe),
            }
        }
    };
    for ep in ENDPOINTS {
        let mut s = Slot {
            pipe: INVALID,
            ov: Box::new(Overlapped {
                // SAFETY: no security attributes and no name; a manual-reset, initially clear event.
                event: unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) },
                ..Default::default()
            }),
            ready: false,
        };
        listen(ep, &mut s);
        slots.push(s);
    }
    let events: Vec<H> = slots.iter().map(|s| s.ov.event).collect();
    loop {
        // SAFETY: events holds n live event handles and outlives the call.
        let r = unsafe { WaitForMultipleObjects(n as u32, events.as_ptr(), 0, INFINITE) };
        let i = r.wrapping_sub(WAIT_OBJECT_0) as usize;
        if i >= n {
            crate::err!("accept_loop", "wait failed: {}", last_error());
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let s = &mut slots[i];
        let mut done = 0u32;
        // SAFETY: s.ov is signalled, so the connect on s.pipe completed; done is a valid out value.
        let ok = s.ready || unsafe { GetOverlappedResult(s.pipe, &mut *s.ov, &mut done, 0) } != 0;
        let pipe = s.pipe;
        if ok {
            let svc = svc.clone();
            let ep = &ENDPOINTS[i];
            spawn_thread(move || connection(svc, ep, pipe));
        } else if pipe != INVALID {
            // SAFETY: pipe is this slot's instance, which failed to connect; listen() replaces it next.
            unsafe { CloseHandle(pipe) };
        }
        listen(&ENDPOINTS[i], &mut slots[i]);
        if slots[i].pipe == INVALID {
            // Out of resources: back off rather than spin.
            // SAFETY: events[i] is slot i's event, never closed.
            unsafe { ResetEvent(events[i]) };
            std::thread::sleep(Duration::from_millis(100));
            listen(&ENDPOINTS[i], &mut slots[i]);
        }
    }
}

fn read_msg(pipe: H, ev: H, buf: &mut [u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut ov = Overlapped {
            event: ev,
            ..Default::default()
        };
        // SAFETY: ev is the connection's event, owned by connection() for the whole loop.
        unsafe { ResetEvent(ev) };
        let mut n = 0u32;
        // SAFETY: the overlapped I/O uses buf (its length passed) and ov, both alive until the call
        // returns; an ERROR_IO_PENDING read is completed by the waiting GetOverlappedResult below
        // before either goes away.
        let mut ok = unsafe {
            ReadFile(
                pipe,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut n,
                &mut ov,
            )
        };
        if ok == 0 && last_error() == ERROR_IO_PENDING {
            // SAFETY: ov and buf are the ones of the pending read; waiting (bWait = 1) completes it.
            ok = unsafe { GetOverlappedResult(pipe, &mut ov, &mut n, 1) };
        }
        let more = ok == 0 && last_error() == ERROR_MORE_DATA;
        if ok == 0 && !more {
            return None;
        }
        out.extend_from_slice(&buf[..n as usize]);
        if !more {
            return Some(out);
        }
        if out.len() > 1 << 20 {
            return None;
        }
    }
}

fn write_msg(pipe: H, ev: H, msg: &[u8]) -> bool {
    let mut ov = Overlapped {
        event: ev,
        ..Default::default()
    };
    // SAFETY: ev is the connection's event, owned by connection() for the whole loop.
    unsafe { ResetEvent(ev) };
    let mut n = 0u32;
    // SAFETY: msg (msg.len() bytes, the length passed) and ov live until this function returns;
    // a pending write is completed by the waiting GetOverlappedResult below.
    let mut ok = unsafe { WriteFile(pipe, msg.as_ptr().cast(), msg.len() as u32, &mut n, &mut ov) };
    if ok == 0 && last_error() == ERROR_IO_PENDING {
        // SAFETY: ov and msg are the ones of the pending write; waiting (bWait = 1) completes it.
        ok = unsafe { GetOverlappedResult(pipe, &mut ov, &mut n, 1) };
    }
    ok != 0 && n as usize == msg.len()
}

fn connection(svc: Arc<Services>, ep: &'static Endpoint, pipe: H) {
    // SAFETY: no security attributes and no name; a manual-reset, initially clear event.
    let ev = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
    let server = EpServer { svc: &svc, ep };
    let mut conn = pdu::Conn::new();
    let mut joined = 0u32;
    let alive = || {
        let mut avail = 0u32;
        // SAFETY: pipe is this connection's open pipe; the null buffer pointers with size 0 only ask
        // whether the pipe is still connected; avail is a valid out value.
        unsafe {
            PeekNamedPipe(
                pipe,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut avail,
                std::ptr::null_mut(),
            ) != 0
        }
    };
    if crate::log::trace_on() {
        let mut pid = 0u32;
        // SAFETY: pipe is this connection's connected pipe; pid is a valid out value.
        unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) };
        crate::trace!("connection", "{} from pid {pid:04x}", ep.name);
    }
    let mut buf = vec![0u8; 8192];
    'conn: while let Some(msg) = read_msg(pipe, ev, &mut buf) {
        let Ok(out) = conn.on_pdu(&msg, &server, &alive) else {
            crate::err!("connection", "{}: protocol error, closing", ep.name);
            break;
        };
        if conn.assoc != joined {
            if joined != 0 {
                svc.leave(joined);
            }
            joined = conn.assoc;
            svc.join(joined);
        }
        for o in out {
            if !write_msg(pipe, ev, &o) {
                break 'conn;
            }
        }
    }
    if joined != 0 {
        svc.leave(joined);
    }
    // SAFETY: pipe and ev are owned by this connection and not used after; each is closed once.
    unsafe {
        DisconnectNamedPipe(pipe);
        CloseHandle(pipe);
        CloseHandle(ev);
    }
}

// ---------- boot ----------

fn monitor(scm: Arc<Scm<WinHost>>, port: H) {
    loop {
        let (mut msg, mut key, mut ov) = (0u32, 0usize, std::ptr::null_mut::<Overlapped>());
        // SAFETY: port is the job's completion port; msg, key and ov are valid out values (ov
        // carries a pid, never dereferenced).
        if unsafe { GetQueuedCompletionStatus(port, &mut msg, &mut key, &mut ov, INFINITE) } == 0 {
            continue;
        }
        if msg == 0 {
            return;
        }
        if msg == JOB_OBJECT_MSG_EXIT_PROCESS || msg == JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS {
            let pid = ov as usize as u32;
            crate::trace!("monitor", "pid {pid:04x} exited");
            if let Some(p) = scm.host.proc_by_pid(pid) {
                scm.on_exit(p);
            }
        }
    }
}

pub fn main() -> i32 {
    init_log();
    let t0 = std::time::Instant::now();
    // SAFETY: GetCurrentProcessId takes no arguments.
    let pid = unsafe { GetCurrentProcessId() };
    // The job reports service process exits; children of services may break away.
    // SAFETY: no security attributes and no name.
    let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    let limits = ExtendedLimit {
        basic: BasicLimit {
            limit_flags: 0x800 | 0x1000, // BREAKAWAY_OK | SILENT_BREAKAWAY_OK
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: INVALID_HANDLE_VALUE with no existing port creates a new port.
    let port = unsafe { CreateIoCompletionPort(INVALID, 0, 0, 1) };
    let cp = CompletionPortInfo {
        key: job as *mut c_void,
        port,
    };
    // SAFETY: classes 9 and 7 take JOBOBJECT_EXTENDED_LIMIT_INFORMATION and
    // JOBOBJECT_ASSOCIATE_COMPLETION_PORT; limits and cp are those repr(C) layouts, alive across
    // the calls, and their sizes are passed.
    unsafe {
        if SetInformationJobObject(
            job,
            9,
            (&limits as *const ExtendedLimit).cast(),
            std::mem::size_of::<ExtendedLimit>() as u32,
        ) == 0
            || SetInformationJobObject(
                job,
                7,
                (&cp as *const CompletionPortInfo).cast(),
                std::mem::size_of::<CompletionPortInfo>() as u32,
            ) == 0
        {
            crate::err!("main", "job setup failed: {}", last_error());
            return last_error() as i32;
        }
    }
    // SAFETY: the event name is a NUL-terminated temporary alive for this statement.
    let started = unsafe {
        CreateEventW(
            std::ptr::null_mut(),
            1,
            0,
            wz("__wine_SvcctlStarted").as_ptr(),
        )
    };
    let current = Key::open(
        None,
        &w("\\Registry\\Machine\\System\\CurrentControlSet\\Control\\ServiceCurrent"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    );
    if current.is_none() {
        crate::err!("main", "cannot create the ServiceCurrent key");
    }
    let timeouts = timeouts();
    let services = load_services();
    // Root-PnP drivers configured as disabled (the `rust` profile disables Wine's HID bus
    // when the device host serves the virtual raw-input devices instead).
    let disabled: Vec<W> = services
        .iter()
        .filter(|s| s.config.start_type == scm::SERVICE_DISABLED)
        .map(|s| s.name.clone())
        .collect();
    let virtual_hid = disabled.iter().any(|n| ndr::eq_icase(n, &w("winebus")));
    let mut qpc = 0i64;
    // SAFETY: qpc is a valid out value.
    unsafe { QueryPerformanceCounter(&mut qpc) };
    let nonce = (qpc as u64) ^ ((pid as u64) << 40) ^ 0x766d_6d00_0000_0000;
    // Each RPC server hands out context handles from its own nonce. A client's rpcrt4 keeps
    // one table of context handles per process, keyed by the wire UUID, each bound to the
    // pipe it came from: with one nonce for all, a plugplay listener and an SCM handle got
    // the same UUID, and the SCM handle's calls went to \pipe\wine_plugplay (setupapi's
    // AddService after cfgmgr32 registered a listener: CreateServiceW failed 1717, the
    // service was never created, dinput hid.c:695 OpenService 1060).
    let (scm_nonce, rpcss_nonce, pnp_nonce) = pdu::context_nonces(nonce);
    crate::trace!(
        "main",
        "{} services, pipe timeout {} ms, loaded at {:?}",
        services.len(),
        timeouts.pipe_ms,
        t0.elapsed()
    );
    let host = WinHost {
        procs: Mutex::new(BTreeMap::new()),
        job,
        service_current: Mutex::new((current, 0)),
        pipe_ms: AtomicU32::new(timeouts.pipe_ms),
        pid,
    };
    let scm = Scm::new(host, services, scm_nonce, timeouts);
    let svc = Arc::new(Services {
        scm: scm.clone(),
        rpcss: Rpcss::new(rpcss_nonce),
        pnp: PlugPlay::new(pnp_nonce, Duration::from_secs(30)),
        next_assoc: AtomicU32::new((nonce as u32) & 0x00ff_0000),
        live: Mutex::new(BTreeMap::new()),
    });
    {
        let svc = svc.clone();
        spawn_thread(move || accept_loop(svc));
    }
    {
        let scm = scm.clone();
        spawn_thread(move || monitor(scm, port));
    }
    // Become a system process: wineserver then exits when only services are left, and
    // tells us through this event.
    let mut shutdown: H = 0;
    // SAFETY: the info buffer is a HANDLE-sized out value (shutdown), as the class requires.
    let st = unsafe {
        NtSetInformationProcess(
            -1,
            PROCESS_WINE_MAKE_PROCESS_SYSTEM,
            (&mut shutdown as *mut H).cast(),
            std::mem::size_of::<*mut H>() as u32,
        )
    };
    if st < 0 {
        crate::err!("main", "cannot become a system process: {st:#x}");
    }
    // Phase 3: mountmgr, nsiproxy and NDIS (and the raw-input devices) served here when the
    // engine's wineserver protocol is the pinned one; otherwise Wine's drivers start.
    let mut root_pnp = root_pnp_services();
    crate::trace!("main", "device host starting at {:?}", t0.elapsed());
    if let Some(dev) = crate::devwin::start(virtual_hid) {
        scm.host_services(&["MountMgr", "nsiproxy", "NDIS"]);
        if dev.raw_input {
            root_pnp.retain(|n| !disabled.iter().any(|d| ndr::eq_icase(d, n)));
        }
    }
    crate::trace!("main", "autostart at {:?}", t0.elapsed());
    scm.autostart(&root_pnp);
    // SAFETY: started is the event created above (a null handle only fails).
    unsafe { SetEvent(started) };
    crate::trace!("main", "started at {:?}: {:?}", t0.elapsed(), scm.states());
    if shutdown != 0 {
        // SAFETY: shutdown is the event wineserver returned above, never closed.
        unsafe { WaitForSingleObject(shutdown, INFINITE) };
    } else {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    crate::trace!("main", "shutting down");
    // SAFETY: port is the job's completion port; message 0 with a null OVERLAPPED stops monitor().
    unsafe { PostQueuedCompletionStatus(port, 0, 0, std::ptr::null_mut()) };
    scm.shutdown();
    0
}
