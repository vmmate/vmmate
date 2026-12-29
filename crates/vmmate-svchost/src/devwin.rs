// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - include/wine/server_protocol.h: no copyright line; generated from server/protocol.def
//   Copyright (C) 2001 Alexandre Julliard
// - include/wine/server.h
//   Copyright (C) 1998 Alexandre Julliard
// - dlls/ntoskrnl.exe/ntoskrnl.c
//   Copyright (C) 2007 Alexandre Julliard
//   Copyright (C) 2010 Damjan Jovanovic
//   Copyright (C) 2016 Sebastian Lackner
//   Copyright (C) 2016 CodeWeavers, Aric Stewart
// - dlls/mountmgr.sys/mountmgr.c
//   Copyright 2008 Alexandre Julliard
//! The driver host's OS side: wineserver's device-manager requests made directly through
//! ntdll's `wine_server_call` (what Wine's ntoskrnl.exe does), the devices' object
//! names and symlinks, the registry values Wine's drivers publish, and the request loop.
//!
//! The request layouts are wineserver protocol 1809 (CrossOver 26.3 / Wine 11.0 sources,
//! `include/wine/server_protocol.h`). They are engine-specific, so the host checks before
//! it serves anything: ntdll must report Wine 11.0 and a fresh device manager must answer
//! "no request pending". Otherwise nothing is created and the SCM starts Wine's own
//! drivers as before (the fallback is the lean profile's behaviour, not a failure).

#![allow(
    non_snake_case,
    reason = "Win32 and NT API names keep their SDK spelling"
)]

use std::ffi::c_void;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

use crate::devices::{Action, DevHost, Kind};
use crate::devproto::{Call, Outcome, STATUS_BUFFER_OVERFLOW, STATUS_CANCELLED, STATUS_PENDING};
use crate::mountmgr::{MountMgr, SizeInfo};
use crate::ndr::w;
use crate::nsi::{NetView, Nsi};
use crate::win::{
    H, KEY_ALL_ACCESS, KEY_READ, Key, OBJ_CASE_INSENSITIVE, ObjectAttributes, REG_OPTION_VOLATILE,
    UnicodeString, ustr, wz,
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> H;
    fn GetProcAddress(module: H, name: *const u8) -> *const c_void;
    fn WaitForSingleObject(h: H, ms: u32) -> u32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtClose(h: H) -> i32;
    fn NtCreateSymbolicLinkObject(
        h: *mut H,
        access: u32,
        attr: *const ObjectAttributes,
        target: *const UnicodeString,
    ) -> i32;
    fn NtOpenFile(
        h: *mut H,
        access: u32,
        attr: *const ObjectAttributes,
        iosb: *mut [usize; 2],
        share: u32,
        options: u32,
    ) -> i32;
    fn NtQueryVolumeInformationFile(
        h: H,
        iosb: *mut [usize; 2],
        buf: *mut c_void,
        len: u32,
        class: u32,
    ) -> i32;
    fn NtQuerySystemInformation(class: u32, buf: *mut c_void, len: u32, ret: *mut u32) -> i32;
}

// Request numbers (enum request, protocol 1809).
const REQ_GET_PROCESS_IDLE_EVENT: i32 = 118;
const REQ_GET_TCP_CONNECTIONS: i32 = 235;
const REQ_GET_UDP_ENDPOINTS: i32 = 236;
const REQ_SET_IRP_RESULT: i32 = 139;
const REQ_CREATE_DEVICE_MANAGER: i32 = 250;
const REQ_CREATE_DEVICE: i32 = 251;
const REQ_GET_NEXT_DEVICE_REQUEST: i32 = 253;
const REQ_SET_KERNEL_OBJECT_PTR: i32 = 255;
/// The Wine version these layouts were taken from.
const WINE_VERSION: &str = "11.0";

const SYNCHRONIZE: u32 = 0x0010_0000;
const SYMBOLIC_LINK_ALL_ACCESS: u32 = 0x000f_0001;
const OBJ_OPENIF: u32 = 0x80;
const OBJ_PERMANENT: u32 = 0x10;
const FILE_DIRECTORY_FILE: u32 = 0x1;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
const REG_BINARY: u32 = 3;
const REG_DWORD: u32 = 4;
const INFINITE: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy)]
struct Iovec {
    ptr: *const c_void,
    size: u32,
}

/// `struct __server_request_info` (include/wine/server.h).
#[repr(C, align(8))]
struct ReqInfo {
    u: [u8; 64],
    data_count: u32,
    reply_data: *mut c_void,
    data: [Iovec; 5],
}

type ServerCall = unsafe extern "C" fn(*mut ReqInfo) -> u32;

/// One wineserver request being built. The input data and the reply buffer are borrowed for
/// `'a`, so they outlive the request and with it the call ([`send`]); the header's size fields
/// are only ever set from them (`request_size` = the data's total, `reply_size` = the reply
/// buffer's length), so the server can neither read nor write past what was handed in.
struct Req<'a> {
    info: ReqInfo,
    /// The input data's total length (u64: no overflow however many pieces).
    data_len: u64,
    reply_len: u32,
    _bufs: PhantomData<(&'a [u8], &'a mut [u8])>,
}

/// The reply header (`union generic_reply` at the start of the request info) after a call.
struct Reply([u8; 64]);

impl Reply {
    fn get32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.0[off..off + 4].try_into().unwrap())
    }
    /// wine_server_reply_size.
    fn reply_size(&self) -> usize {
        self.get32(4) as usize
    }
}

impl<'a> Req<'a> {
    fn new(req: i32) -> Req<'a> {
        let mut r = Req {
            info: ReqInfo {
                u: [0; 64],
                data_count: 0,
                reply_data: std::ptr::null_mut(),
                data: [Iovec {
                    ptr: std::ptr::null(),
                    size: 0,
                }; 5],
            },
            data_len: 0,
            reply_len: 0,
            _bufs: PhantomData,
        };
        r.info.u[0..4].copy_from_slice(&req.to_le_bytes());
        r
    }
    /// A request field (offset 12 on: 0..12 is the header, which [`send`] fills).
    fn put32(&mut self, off: usize, v: u32) {
        debug_assert!(off >= 12, "request header field {off}");
        self.info.u[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(&mut self, off: usize, v: u64) {
        debug_assert!(off >= 12, "request header field {off}");
        self.info.u[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    /// wine_server_add_data. Pieces past the fifth, or of 4 GiB or more, are dropped (as
    /// Wine's, which has room for five; no request here sends that much).
    fn add_data(&mut self, d: &'a [u8]) {
        let Ok(size) = u32::try_from(d.len()) else {
            return;
        };
        if d.is_empty() || self.info.data_count as usize >= self.info.data.len() {
            return;
        }
        self.info.data[self.info.data_count as usize] = Iovec {
            ptr: d.as_ptr().cast(),
            size,
        };
        self.info.data_count += 1;
        self.data_len += u64::from(size);
    }
    /// wine_server_set_reply (buffers of 4 GiB or more offer the first 4 GiB - 1).
    fn set_reply(&mut self, buf: &'a mut [u8]) {
        self.info.reply_data = buf.as_mut_ptr().cast();
        self.reply_len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
    }
}

/// Sends `r` through `call` (wine_server_call); returns the status and the reply header.
/// Taking `r` by value ends its borrows of the data and reply buffers here.
///
/// # Safety
/// `call` is ntdll's `wine_server_call` of the protocol these request layouts were taken from
/// (WINE_VERSION, checked by the caller).
unsafe fn send(call: ServerCall, mut r: Req<'_>) -> (u32, Reply) {
    // The header from the borrowed buffers alone: request_size = what the data pieces hold,
    // reply_size = the reply buffer's length (0 without one). Data over 4 GiB cannot be
    // described in the header: refused here without a call (no request sends that much).
    const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
    let Ok(request_size) = u32::try_from(r.data_len) else {
        return (STATUS_INVALID_PARAMETER, Reply([0; 64]));
    };
    r.info.u[4..8].copy_from_slice(&request_size.to_le_bytes());
    r.info.u[8..12].copy_from_slice(&r.reply_len.to_le_bytes());
    // SAFETY: call is wine_server_call (caller contract). r.info is laid out as
    // __server_request_info; its data pieces point to slices borrowed for r's lifetime ('a,
    // alive across this call) and their sizes are those slices' lengths; reply_data is null
    // with reply_size 0, or a mutable slice borrowed for 'a whose length is reply_size.
    let st = unsafe { call(&mut r.info) };
    (st, Reply(r.info.u))
}

struct Server {
    call: ServerCall,
    manager: H,
}

// SAFETY: the manager handle and the wine_server_call pointer are process-wide values
// with no thread affinity; Server holds nothing else.
unsafe impl Send for Server {}

impl Server {
    fn call(&self, r: Req<'_>) -> (u32, Reply) {
        // SAFETY: self.call is ntdll's wine_server_call; start() checked the pinned protocol
        // before making the Server.
        unsafe { send(self.call, r) }
    }

    fn create_device(&self, ptr: u64, name: &[u16]) -> u32 {
        let mut r = Req::new(REQ_CREATE_DEVICE);
        r.put32(12, 0);
        r.put64(16, ptr);
        r.put32(24, self.manager as u32);
        let bytes: Vec<u8> = name.iter().flat_map(|c| c.to_le_bytes()).collect();
        r.add_data(&bytes);
        self.call(r).0
    }

    fn set_kernel_object_ptr(&self, handle: u32, ptr: u64) -> u32 {
        let mut r = Req::new(REQ_SET_KERNEL_OBJECT_PTR);
        r.put32(12, self.manager as u32);
        r.put32(16, handle);
        r.put64(24, ptr);
        self.call(r).0
    }

    fn set_irp_result(&self, irp: u32, status: u32) -> u32 {
        self.complete_irp(irp, status, 0, &[])
    }

    /// set_irp_result with `IoStatus.Information` = `info` and the output bytes.
    fn complete_irp(&self, irp: u32, status: u32, info: u32, out: &[u8]) -> u32 {
        let mut r = Req::new(REQ_SET_IRP_RESULT);
        r.put32(12, irp);
        r.put32(16, status);
        r.put32(20, info);
        r.add_data(out);
        self.call(r).0
    }
}

/// What the previous request's answer was, for the next get_next_device_request.
enum Prev {
    None,
    Done {
        irp: u32,
        status: u32,
        info: u32,
        out: Vec<u8>,
    },
    Pending {
        token: u64,
    },
}

fn ntdll_proc(name: &std::ffi::CStr) -> *const c_void {
    // SAFETY: both names are NUL-terminated (wz, a C string literal); GetModuleHandleW does
    // not add a reference, and ntdll stays loaded for the whole process.
    unsafe {
        GetProcAddress(
            GetModuleHandleW(wz("ntdll.dll").as_ptr()),
            name.as_ptr().cast(),
        )
    }
}

/// The input-idle event of a GUI process (`get_process_idle_event`, what win32u's
/// `NtUserWaitForInputIdle` waits on), for the boot step: None when the engine is not the
/// pinned protocol or the process has no such event (not a GUI image).
pub(crate) fn process_idle_event(process: H) -> Option<H> {
    if !protocol_pinned() {
        return None;
    }
    let p = ntdll_proc(c"wine_server_call");
    if p.is_null() {
        return None;
    }
    // SAFETY: p is ntdll's non-null wine_server_call export, whose C signature
    // (unsigned int (*)(void *)) is ServerCall's.
    let call: ServerCall = unsafe { std::mem::transmute(p) };
    let mut r = Req::new(REQ_GET_PROCESS_IDLE_EVENT);
    r.put32(12, process as u32);
    // SAFETY: call is ntdll's wine_server_call, resolved only after protocol_pinned().
    let (st, rep) = unsafe { send(call, r) };
    let event = rep.get32(8) as H;
    (st == 0 && event != 0).then_some(event)
}

/// The environment's TCP sockets as the wineserver holds them (`get_tcp_connections`, what
/// Wine's nsiproxy.sys asks): `union tcp_connection` records for a MIB state filter. Empty
/// when the engine is not the pinned protocol.
pub(crate) fn server_tcp_connections(filter: u32) -> Vec<[u8; crate::nsi::TCP_CONN_SIZE]> {
    server_records::<{ crate::nsi::TCP_CONN_SIZE }>(REQ_GET_TCP_CONNECTIONS, Some(filter))
}

/// The environment's UDP sockets as the wineserver holds them (`get_udp_endpoints`, what
/// Wine's nsiproxy.sys asks): `union udp_endpoint` records. Empty when the engine is not
/// the pinned protocol.
pub(crate) fn server_udp_endpoints() -> Vec<[u8; crate::nsi::UDP_ENDPOINT_SIZE]> {
    server_records::<{ crate::nsi::UDP_ENDPOINT_SIZE }>(REQ_GET_UDP_ENDPOINTS, None)
}

/// A wineserver request answering `count` (at reply offset 8) records of SIZE bytes, retried
/// with a larger buffer on STATUS_BUFFER_TOO_SMALL; `arg`: a u32 at request offset 12.
fn server_records<const SIZE: usize>(req: i32, arg: Option<u32>) -> Vec<[u8; SIZE]> {
    const STATUS_BUFFER_TOO_SMALL: u32 = 0xC000_0023;
    if !protocol_pinned() {
        return vec![];
    }
    let p = ntdll_proc(c"wine_server_call");
    if p.is_null() {
        return vec![];
    }
    // SAFETY: p is ntdll's non-null wine_server_call export, whose C signature
    // (unsigned int (*)(void *)) is ServerCall's.
    let call: ServerCall = unsafe { std::mem::transmute(p) };
    let mut want = 64usize;
    for _ in 0..4 {
        let mut buf = vec![0u8; want * SIZE];
        let mut r = Req::new(req);
        if let Some(a) = arg {
            r.put32(12, a);
        }
        r.set_reply(&mut buf);
        // SAFETY: call is ntdll's wine_server_call, resolved only after protocol_pinned().
        let (st, rep) = unsafe { send(call, r) };
        let count = rep.get32(8) as usize;
        if st == STATUS_BUFFER_TOO_SMALL {
            want = count + 16;
            continue;
        }
        if st != 0 {
            return vec![];
        }
        return buf
            .as_chunks::<SIZE>()
            .0
            .iter()
            .take(count)
            .copied()
            .collect();
    }
    vec![]
}

/// Whether the engine speaks the wineserver protocol these layouts were taken from.
pub(crate) fn protocol_pinned() -> bool {
    wine_version().as_deref() == Some(WINE_VERSION)
}

fn wine_version() -> Option<String> {
    let p = ntdll_proc(c"wine_get_version");
    if p.is_null() {
        return None;
    }
    // SAFETY: p is ntdll's non-null wine_get_version export: const char *(void).
    let f: unsafe extern "C" fn() -> *const u8 = unsafe { std::mem::transmute(p) };
    // SAFETY: wine_get_version returns a pointer to a static NUL-terminated string.
    let s = unsafe { std::ffi::CStr::from_ptr(f().cast()) };
    Some(s.to_string_lossy().into_owned())
}

fn attr(name: &UnicodeString, attributes: u32) -> ObjectAttributes {
    ObjectAttributes {
        len: std::mem::size_of::<ObjectAttributes>() as u32,
        root: 0,
        name,
        attributes,
        sd: std::ptr::null_mut(),
        qos: std::ptr::null_mut(),
    }
}

fn symlink(link: &[u16], target: &[u16]) -> i32 {
    let (l, t) = (ustr(link), ustr(target));
    let a = attr(&l, OBJ_CASE_INSENSITIVE | OBJ_OPENIF | OBJ_PERMANENT);
    let mut h: H = 0;
    // SAFETY: h is a valid out handle; a and t point at live structures whose UNICODE_STRINGs
    // borrow link/target, which outlive the call.
    let st = unsafe { NtCreateSymbolicLinkObject(&mut h, SYMBOLIC_LINK_ALL_ACCESS, &a, &t) };
    if st >= 0 {
        // SAFETY: h is the link handle just created and owned here; closed once.
        unsafe { NtClose(h) };
    }
    st
}

/// Open a drive's root directory (`\??\c:\`, resolved by ntdll through dosdevices).
fn open_root(letter: u8) -> Option<H> {
    let name = w(&format!("\\??\\{}:\\", letter as char));
    let n = ustr(&name);
    let a = attr(&n, OBJ_CASE_INSENSITIVE);
    let mut h: H = 0;
    let mut io = [0usize; 2];
    // SAFETY: h and io (an IO_STATUS_BLOCK, two pointer-sized words) are valid out values;
    // a's UNICODE_STRING borrows name, which lives until the end of the function.
    let st = unsafe {
        NtOpenFile(
            &mut h,
            SYNCHRONIZE,
            &a,
            &mut io,
            7,
            FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        )
    };
    (st >= 0).then_some(h)
}

/// The environment's drive letters (its dosdevices entries).
fn drive_letters() -> Vec<u8> {
    (b'a'..=b'z')
        .filter(|&l| match open_root(l) {
            Some(h) => {
                // SAFETY: h is the directory handle open_root just returned and owns; closed once.
                unsafe { NtClose(h) };
                true
            }
            None => false,
        })
        .collect()
}

/// Free space of a drive (FileFsFullSizeInformation on its root: ntdll's statfs, which
/// never comes back to this host).
fn drive_size(letter: u8) -> Result<SizeInfo, u32> {
    let h = open_root(letter).ok_or(crate::devproto::STATUS_NO_SUCH_DEVICE)?;
    let mut b = [0u8; 32];
    let mut io = [0usize; 2];
    // SAFETY: h is an open root handle; io is an IO_STATUS_BLOCK; b is 32 writable bytes,
    // the size of FILE_FS_FULL_SIZE_INFORMATION (class 7), and 32 is passed as its length.
    let st = unsafe { NtQueryVolumeInformationFile(h, &mut io, b.as_mut_ptr().cast(), 32, 7) };
    // SAFETY: h is owned here and not used after this close.
    unsafe { NtClose(h) };
    if st < 0 {
        return Err(st as u32);
    }
    let q = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    Ok(SizeInfo {
        total_units: q(0),
        caller_available_units: q(8),
        actual_available_units: q(16),
        sectors_per_unit: q(24) as u32,
        bytes_per_sector: (q(24) >> 32) as u32,
    })
}

fn boot_time() -> u64 {
    // SYSTEM_TIMEOFDAY_INFORMATION: BootTime first.
    let mut b = [0u8; 48];
    // SAFETY: b is 48 writable bytes, the size of SYSTEM_TIMEOFDAY_INFORMATION (class 3), passed
    // as the length; the return-length pointer may be null.
    let st =
        unsafe { NtQuerySystemInformation(3, b.as_mut_ptr().cast(), 48, std::ptr::null_mut()) };
    if st < 0 {
        return 0;
    }
    u64::from_le_bytes(b[0..8].try_into().unwrap())
}

/// The registry values Wine's mountmgr publishes (volatile keys).
fn publish_mountmgr(m: &MountMgr) {
    if let Some(k) = Key::open(
        None,
        &w("\\Registry\\Machine\\System\\MountedDevices"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    ) {
        for (name, id) in m.mounted_devices() {
            k.set(&crate::ndr::s(&name), REG_BINARY, &id);
        }
    }
    let _ = Key::open(
        None,
        &w("\\Registry\\Machine\\HARDWARE\\DEVICEMAP\\Scsi"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    );
}

/// The attached serial ports (`HKLM\Software\Wine\Ports`, written by the controller) as
/// Wine's mountmgr publishes them: SERIALCOMM values and `\??\COMn` links.
/// Returns how many ports were published.
fn publish_serial() -> usize {
    let Some(k) = Key::open(
        None,
        &w("\\Registry\\Machine\\Software\\Wine\\Ports"),
        KEY_READ,
        None,
    ) else {
        return 0;
    };
    let ports = crate::serialports::ports(&k.values());
    if ports.is_empty() {
        return 0;
    }
    for (l, t) in crate::serialports::links(&ports) {
        let st = symlink(&w(&l), &w(&t));
        if st < 0 {
            crate::err!("publish_serial", "symlink {l}: {st:#x}");
        }
    }
    let map = Key::open(
        None,
        &w("\\Registry\\Machine\\HARDWARE\\DEVICEMAP"),
        KEY_ALL_ACCESS,
        Some(REG_OPTION_VOLATILE),
    );
    let comm = map.as_ref().and_then(|m| {
        Key::open(
            Some(m),
            &w("SERIALCOMM"),
            KEY_ALL_ACCESS,
            Some(REG_OPTION_VOLATILE),
        )
    });
    match comm {
        Some(c) => {
            for (name, value) in crate::serialports::serialcomm(&ports) {
                let mut data: Vec<u8> = value.encode_utf16().flat_map(u16::to_le_bytes).collect();
                data.extend([0, 0]);
                c.set(&name, crate::config::REG_SZ, &data);
            }
        }
        None => crate::err!(
            "publish_serial",
            "cannot create HARDWARE\\DEVICEMAP\\SERIALCOMM"
        ),
    }
    ports.len()
}

/// Link the registry's mouse/keyboard interfaces of Wine's virtual HID devices to the
/// raw-input devices and mark them present (`#\Control\Linked`, what ntoskrnl's
/// IoSetDeviceInterfaceState writes). Returns how many links were made.
fn publish_raw_input(host: &DevHost) -> usize {
    let target = |h: u32| {
        host.devices
            .iter()
            .find(|d| d.kind == Kind::RawInput(h))
            .map(|d| d.name.clone())
    };
    let mut made = 0;
    for (_, guid, _) in crate::hid::INTERFACES {
        let class = format!(
            "\\Registry\\Machine\\System\\CurrentControlSet\\Control\\DeviceClasses\\{guid}"
        );
        let Some(ck) = Key::open(None, &w(&class), KEY_READ, None) else {
            continue;
        };
        for inst in ck.subkeys().into_iter().take(64) {
            let Some(ik) = Key::open(Some(&ck), &inst, KEY_READ, None) else {
                continue;
            };
            let Some(hash) = Key::open(Some(&ik), &w("#"), KEY_ALL_ACCESS, None) else {
                continue;
            };
            let Some((crate::config::REG_SZ, data)) = hash.get("SymbolicLink") else {
                continue;
            };
            let value: Vec<u16> = data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .take_while(|&c| c != 0)
                .collect();
            let Some((h, link)) = crate::hid::link_for(&value) else {
                continue;
            };
            let Some(t) = target(h) else { continue };
            let st = symlink(&link, &t);
            if st < 0 {
                crate::err!(
                    "publish_raw_input",
                    "symlink {}: {st:#x}",
                    crate::ndr::s(&link)
                );
                continue;
            }
            if let Some(c) = Key::open(
                Some(&hash),
                &w("Control"),
                KEY_ALL_ACCESS,
                Some(REG_OPTION_VOLATILE),
            ) {
                c.set("Linked", REG_DWORD, &1u32.to_le_bytes());
            }
            made += 1;
        }
    }
    made
}

/// What the host serves, for the SCM.
pub struct Started {
    /// The virtual raw-input devices are up (Wine's HID stack must not start).
    pub raw_input: bool,
}

/// Start the driver host: devices, links, registry, and the request thread. `raw_input`:
/// also serve the virtual raw-input devices. None: not started (the engine's protocol is
/// not the one pinned here, or a device could not be created) and nothing is left behind.
pub fn start(raw_input: bool) -> Option<Started> {
    match wine_version() {
        Some(v) if v == WINE_VERSION => {}
        v => {
            crate::trace!(
                "devhost",
                "Wine {v:?} is not {WINE_VERSION}: drivers stay Wine's"
            );
            return None;
        }
    }
    let p = ntdll_proc(c"wine_server_call");
    if p.is_null() {
        return None;
    }
    // SAFETY: p is ntdll's non-null wine_server_call export, whose C signature
    // (unsigned int (*)(void *)) is ServerCall's.
    let call: ServerCall = unsafe { std::mem::transmute(p) };
    let mut r = Req::new(REQ_CREATE_DEVICE_MANAGER);
    r.put32(12, SYNCHRONIZE);
    r.put32(16, 0);
    // SAFETY: call is ntdll's wine_server_call; the version was checked to be WINE_VERSION above.
    let (st, rep) = unsafe { send(call, r) };
    let manager = rep.get32(8) as H;
    if st != 0 || manager == 0 {
        crate::err!("devhost", "create_device_manager: {st:#x}");
        return None;
    }
    let server = Server { call, manager };
    // Probe: a new manager has nothing queued.
    let mut r = Req::new(REQ_GET_NEXT_DEVICE_REQUEST);
    r.put32(12, manager as u32);
    let mut probe = [0u8; 16];
    r.set_reply(&mut probe);
    let (st, _) = server.call(r);
    if st != STATUS_PENDING {
        crate::err!(
            "devhost",
            "protocol probe answered {st:#x}: drivers stay Wine's"
        );
        // SAFETY: manager is the device manager handle created above and owned here.
        unsafe { NtClose(manager) };
        return None;
    }
    let letters = drive_letters();
    let host = DevHost::new(
        MountMgr::new(&letters),
        Nsi::new({
            let view = NetView {
                tcp: Some(server_tcp_connections),
                udp: Some(server_udp_endpoints),
                ..NetView::sandbox(boot_time())
            };
            if crate::nsi::virtual_adapter_wanted(
                std::env::var("VMMATE_VIRTUAL_ADAPTER").ok().as_deref(),
                std::env::var("VMMATE_NETNS").ok().as_deref(),
            ) {
                view.with_virtual_adapter()
            } else {
                view
            }
        }),
        raw_input,
    );
    for (i, d) in host.devices.iter().enumerate() {
        let st = server.create_device(DevHost::device_ptr(i), &d.name);
        if st != 0 {
            crate::err!(
                "devhost",
                "create_device {}: {st:#x}",
                crate::ndr::s(&d.name)
            );
            // Closing the manager deletes every device made so far.
            // SAFETY: manager is owned here and not used after this close (start returns None).
            unsafe { NtClose(manager) };
            return None;
        }
    }
    let mut links = host.mount.symlinks();
    links.push((w("\\??\\Nsi"), w("\\Device\\Nsi")));
    for (l, t) in &links {
        let st = symlink(l, t);
        if st < 0 {
            crate::err!("devhost", "symlink {}: {st:#x}", crate::ndr::s(l));
        }
    }
    publish_mountmgr(&host.mount);
    let serial_ports = publish_serial();
    let hid_links = if raw_input {
        publish_raw_input(&host)
    } else {
        0
    };
    crate::trace!(
        "devhost",
        "serving drives {:?}, nsi (loopback), {} devices, {hid_links} raw-input links, {serial_ports} serial ports",
        String::from_utf8_lossy(&letters),
        host.devices.len()
    );
    crate::win::spawn_thread(move || serve(server, host));
    Some(Started {
        raw_input: raw_input && hid_links > 0,
    })
}

fn serve(server: Server, mut host: DevHost) {
    let mut buf = vec![0u8; 4096];
    let mut prev = Prev::None;
    let mut size = drive_size;
    let mut errors = 0u32;
    let mut grown = false;
    loop {
        // A large request grew the buffer: give the memory back once it was served (the
        // host stays at its idle footprint), but not right after growing it for the retry.
        if !std::mem::take(&mut grown) && buf.len() > 1 << 20 {
            buf = vec![0u8; 4096];
        }
        let mut r = Req::new(REQ_GET_NEXT_DEVICE_REQUEST);
        r.put32(12, server.manager as u32);
        match &prev {
            Prev::None => {}
            Prev::Done {
                irp,
                status,
                info,
                out,
            } => {
                r.put32(16, *irp);
                r.put32(20, *status);
                r.put32(36, *status);
                r.put32(40, *info);
                r.add_data(out);
            }
            Prev::Pending { token } => {
                r.put32(20, STATUS_PENDING);
                r.put64(24, *token);
                r.put32(32, 1);
            }
        }
        r.set_reply(&mut buf);
        let (st, rep) = server.call(r);
        let pending_token = match prev {
            Prev::Pending { token } => Some(token),
            _ => None,
        };
        prev = Prev::None;
        // The server has taken the previous answer (also when the next request did not
        // fit): every pending echo is known to it now, so the due ones can complete.
        if matches!(st, 0 | STATUS_PENDING | STATUS_BUFFER_OVERFLOW) {
            for (h, Outcome::Done { status, info, out }) in host.due_echoes(Instant::now()) {
                let st = server.complete_irp(h, status, info, &out);
                if st != 0 {
                    crate::err!("devhost", "set_irp_result (icmp echo): {st:#x}");
                }
            }
        }
        match st {
            0 => {}
            STATUS_PENDING => {
                // Wake for the next echo that is due, else only for a request.
                let ms = host.next_echo_in(Instant::now()).map_or(INFINITE, |d| {
                    u32::try_from(d.as_millis().saturating_add(1)).unwrap_or(INFINITE - 1)
                });
                // SAFETY: server.manager is the device manager handle, open for the life of this thread.
                unsafe { WaitForSingleObject(server.manager, ms) };
                continue;
            }
            STATUS_BUFFER_OVERFLOW => {
                // The request stays at the head of the queue until a buffer takes its whole
                // input, even one over MAX_IN (refused below once received): grow to it.
                let need = (rep.get32(56) as usize).max(4096);
                if buf
                    .try_reserve_exact(need.saturating_sub(buf.len()))
                    .is_ok()
                {
                    buf.resize(need, 0);
                    grown = true;
                } else {
                    crate::err!("devhost", "request of {need} bytes: no memory, retrying");
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
            st => {
                if let Some(t) = pending_token {
                    host.drop_pending(t);
                }
                crate::err!("devhost", "get_next_device_request: {st:#x}");
                // The manager is gone (wineserver shutting down) or the protocol broke:
                // stop instead of spinning.
                errors += 1;
                if errors >= 20 {
                    crate::err!("devhost", "giving up after {errors} errors");
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        }
        errors = 0;
        let irp = rep.get32(40);
        if let Some(Outcome::Done { status, info, out }) =
            crate::devproto::oversize(rep.get32(56) as usize)
        {
            crate::err!("devhost", "request of {} bytes refused", rep.get32(56));
            prev = Prev::Done {
                irp,
                status,
                info,
                out,
            };
            continue;
        }
        let in_size = (rep.get32(56) as usize)
            .min(rep.reply_size())
            .min(buf.len());
        let Some(call) = Call::parse(&rep.0[8..40]) else {
            crate::err!("devhost", "unknown request type {}", rep.get32(8));
            prev = Prev::Done {
                irp,
                status: crate::devproto::STATUS_NOT_SUPPORTED,
                info: 0,
                out: Vec::new(),
            };
            continue;
        };
        let create_file = match call {
            Call::Create { file, .. } => Some(file),
            _ => None,
        };
        match host.dispatch(call, &buf[..in_size], irp, &mut size) {
            Action::Reply(Outcome::Done { status, info, out }) => {
                prev = Prev::Done {
                    irp,
                    status,
                    info,
                    out,
                }
            }
            Action::Open { ptr } => {
                let st = create_file.map_or(1, |f| server.set_kernel_object_ptr(f, ptr));
                if st != 0 {
                    crate::err!("devhost", "set_kernel_object_ptr: {st:#x}");
                }
                prev = Prev::Done {
                    irp,
                    status: 0,
                    info: 0,
                    out: Vec::new(),
                };
            }
            Action::Pend { token } => prev = Prev::Pending { token },
            Action::Complete { handles } => {
                for h in handles {
                    server.set_irp_result(h, STATUS_CANCELLED);
                }
                prev = Prev::Done {
                    irp,
                    status: 0,
                    info: 0,
                    out: Vec::new(),
                };
            }
        }
    }
}
