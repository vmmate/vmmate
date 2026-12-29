//! `--serial <COMn> <out> [<denied>]`: a Windows serial client against a fake device (a pty
//! the e2e host holds, attached to the environment as COMn).
//!
//! It finds the port the ways Windows apps do (SERIALCOMM, QueryDosDevice, SetupAPI's Ports
//! class and COM-port interface), opens `\\.\COMn`, sets a non-standard and then a standard
//! DCB (rate, parity, stop bits, DTR/RTS), timeouts, modem lines and purges, and talks a
//! line protocol with the host, which answers with what it saw on its side of the device
//! (the termios the guest set, the bytes it wrote). `<denied>`: a device node that is not
//! attached (`\\?\unix\dev\ttysNNN`), whose open must be refused by the sandbox.
//! Every step goes to `<out>` as `ok <step> <detail>` or `FAIL <step> <detail>`; the exit
//! code is the number of failures.

use std::ffi::c_void;

type Handle = isize;
const INVALID: Handle = -1;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Dcb {
    len: u32,
    baud: u32,
    flags: u32,
    reserved: u16,
    xon_lim: u16,
    xoff_lim: u16,
    byte_size: u8,
    parity: u8,
    stop_bits: u8,
    xon: i8,
    xoff: i8,
    error_char: i8,
    eof: i8,
    evt: i8,
    reserved1: u16,
}

#[repr(C)]
#[derive(Default)]
struct Timeouts {
    read_interval: u32,
    read_multiplier: u32,
    read_constant: u32,
    write_multiplier: u32,
    write_constant: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid(u32, u16, u16, [u8; 8]);

const PORTS_CLASS: Guid = Guid(
    0x4d36_e978,
    0xe325,
    0x11ce,
    [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
);
const COMPORT_IFACE: Guid = Guid(
    0x86e0_d1e0,
    0x8089,
    0x11d0,
    [0x9c, 0xe4, 0x08, 0xa0, 0xc9, 0xe7, 0xae, 0x4e],
);

#[repr(C)]
struct DevInfoData {
    size: u32,
    class: Guid,
    dev_inst: u32,
    reserved: usize,
}

#[repr(C)]
struct IfaceData {
    size: u32,
    class: Guid,
    flags: u32,
    reserved: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        sa: *mut c_void,
        disp: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn ReadFile(h: Handle, buf: *mut u8, n: u32, read: *mut u32, ov: *mut c_void) -> i32;
    fn WriteFile(h: Handle, buf: *const u8, n: u32, written: *mut u32, ov: *mut c_void) -> i32;
    fn GetCommState(h: Handle, dcb: *mut Dcb) -> i32;
    fn SetCommState(h: Handle, dcb: *const Dcb) -> i32;
    fn SetCommTimeouts(h: Handle, t: *const Timeouts) -> i32;
    fn GetCommTimeouts(h: Handle, t: *mut Timeouts) -> i32;
    fn GetCommModemStatus(h: Handle, stat: *mut u32) -> i32;
    fn EscapeCommFunction(h: Handle, func: u32) -> i32;
    fn PurgeComm(h: Handle, flags: u32) -> i32;
    fn QueryDosDeviceW(name: *const u16, target: *mut u16, max: u32) -> u32;
    fn GetLastError() -> u32;
    fn GetTickCount() -> u32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(key: isize, sub: *const u16, opts: u32, sam: u32, out: *mut isize) -> i32;
    fn RegEnumValueW(
        key: isize,
        i: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        ty: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    fn RegQueryValueExW(
        key: isize,
        name: *const u16,
        reserved: *mut u32,
        ty: *mut u32,
        data: *mut u8,
        len: *mut u32,
    ) -> i32;
    fn RegCloseKey(key: isize) -> i32;
}

#[link(name = "setupapi")]
unsafe extern "system" {
    fn SetupDiGetClassDevsW(
        class: *const Guid,
        enumerator: *const u16,
        parent: isize,
        flags: u32,
    ) -> isize;
    fn SetupDiEnumDeviceInfo(set: isize, i: u32, data: *mut DevInfoData) -> i32;
    fn SetupDiGetDeviceRegistryPropertyW(
        set: isize,
        data: *mut DevInfoData,
        prop: u32,
        ty: *mut u32,
        buf: *mut u8,
        size: u32,
        needed: *mut u32,
    ) -> i32;
    fn SetupDiGetDeviceInstanceIdW(
        set: isize,
        data: *mut DevInfoData,
        buf: *mut u16,
        size: u32,
        needed: *mut u32,
    ) -> i32;
    fn SetupDiOpenDevRegKey(
        set: isize,
        data: *mut DevInfoData,
        scope: u32,
        profile: u32,
        key_type: u32,
        sam: u32,
    ) -> isize;
    fn SetupDiEnumDeviceInterfaces(
        set: isize,
        data: *mut DevInfoData,
        iface: *const Guid,
        i: u32,
        out: *mut IfaceData,
    ) -> i32;
    fn SetupDiDestroyDeviceInfoList(set: isize) -> i32;
}

const GENERIC_RW: u32 = 0x8000_0000 | 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const HKLM: isize = 0x8000_0002u32 as i32 as isize;
const KEY_READ: u32 = 0x2_0019;
const DIGCF_PRESENT: u32 = 2;
const DIGCF_DEVICEINTERFACE: u32 = 0x10;
const SPDRP_HARDWAREID: u32 = 1;
const SPDRP_FRIENDLYNAME: u32 = 0x0c;
const DICS_FLAG_GLOBAL: u32 = 1;
const DIREG_DEV: u32 = 1;
const SETRTS: u32 = 3;
const CLRRTS: u32 = 4;
const SETDTR: u32 = 5;
const CLRDTR: u32 = 6;
const PURGE_TXCLEAR: u32 = 4;
const PURGE_RXCLEAR: u32 = 8;
const ODDPARITY: u8 = 1;
const ONESTOPBIT: u8 = 0;
const TWOSTOPBITS: u8 = 2;
const NOPARITY: u8 = 0;
/// fBinary | fDtrControl=ENABLE (bit 4) | fRtsControl=ENABLE (bit 12).
const FLAGS_BINARY_DTR_RTS: u32 = 1 | (1 << 4) | (1 << 12);

fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn from_w(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
}

/// NUL-separated, double-NUL-terminated list.
fn multi_w(b: &[u16]) -> Vec<String> {
    b.split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

struct Log {
    lines: Vec<String>,
    fails: i32,
}

impl Log {
    fn check(&mut self, ok: bool, step: &str, detail: impl AsRef<str>) -> bool {
        self.lines.push(format!(
            "{} {step} {}",
            if ok { "ok" } else { "FAIL" },
            detail.as_ref()
        ));
        if !ok {
            self.fails += 1;
        }
        ok
    }
}

fn serialcomm() -> Vec<(String, String)> {
    let mut out = vec![];
    let mut k: isize = 0;
    // SAFETY: valid strings and out-pointer.
    if unsafe {
        RegOpenKeyExW(
            HKLM,
            wz("HARDWARE\\DEVICEMAP\\SERIALCOMM").as_ptr(),
            0,
            KEY_READ,
            &mut k,
        )
    } != 0
    {
        return out;
    }
    for i in 0..64 {
        let mut name = [0u16; 256];
        let mut data = [0u16; 256];
        let (mut nl, mut dl, mut ty) = (256u32, 512u32, 0u32);
        // SAFETY: buffers sized as passed.
        let r = unsafe {
            RegEnumValueW(
                k,
                i,
                name.as_mut_ptr(),
                &mut nl,
                std::ptr::null_mut(),
                &mut ty,
                data.as_mut_ptr().cast(),
                &mut dl,
            )
        };
        if r != 0 {
            break;
        }
        out.push((from_w(&name), from_w(&data)));
    }
    // SAFETY: k is open.
    unsafe { RegCloseKey(k) };
    out
}

fn query_dos_device(name: Option<&str>) -> Vec<String> {
    let mut buf = vec![0u16; 65536];
    let n = name.map(wz);
    // SAFETY: buf sized as passed; name NUL-terminated or null.
    let len = unsafe {
        QueryDosDeviceW(
            n.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    };
    if len == 0 {
        return vec![];
    }
    multi_w(&buf[..len as usize])
}

/// (port name, friendly name, instance id, hardware ids) of the Ports class.
fn setupapi_ports() -> Vec<(String, String, String, Vec<String>)> {
    let mut out = vec![];
    // SAFETY: a valid GUID; the set is destroyed below.
    let set = unsafe { SetupDiGetClassDevsW(&PORTS_CLASS, std::ptr::null(), 0, DIGCF_PRESENT) };
    if set == INVALID {
        return out;
    }
    for i in 0..64 {
        let mut d = DevInfoData {
            size: std::mem::size_of::<DevInfoData>() as u32,
            class: PORTS_CLASS,
            dev_inst: 0,
            reserved: 0,
        };
        // SAFETY: d.size set.
        if unsafe { SetupDiEnumDeviceInfo(set, i, &mut d) } == 0 {
            break;
        }
        let prop = |d: &mut DevInfoData, p: u32| {
            let mut buf = [0u16; 512];
            let mut ty = 0u32;
            // SAFETY: buf sized as passed (bytes).
            let ok = unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    set,
                    d,
                    p,
                    &mut ty,
                    buf.as_mut_ptr().cast(),
                    1024,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 { None } else { Some(buf) }
        };
        let friendly = prop(&mut d, SPDRP_FRIENDLYNAME)
            .map(|b| from_w(&b))
            .unwrap_or_default();
        let hwids = prop(&mut d, SPDRP_HARDWAREID)
            .map(|b| multi_w(&b))
            .unwrap_or_default();
        let mut inst = [0u16; 512];
        // SAFETY: inst sized as passed.
        unsafe {
            SetupDiGetDeviceInstanceIdW(set, &mut d, inst.as_mut_ptr(), 512, std::ptr::null_mut())
        };
        // SAFETY: d is an enumerated device.
        let k =
            unsafe { SetupDiOpenDevRegKey(set, &mut d, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_READ) };
        let mut port = String::new();
        if k != INVALID && k != 0 {
            let mut buf = [0u16; 64];
            let mut len = 128u32;
            // SAFETY: buf sized as passed.
            if unsafe {
                RegQueryValueExW(
                    k,
                    wz("PortName").as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut len,
                )
            } == 0
            {
                port = from_w(&buf);
            }
            // SAFETY: k is open.
            unsafe { RegCloseKey(k) };
        }
        out.push((port, friendly, from_w(&inst), hwids));
    }
    // SAFETY: set from SetupDiGetClassDevsW.
    unsafe { SetupDiDestroyDeviceInfoList(set) };
    out
}

fn comport_interfaces() -> u32 {
    // SAFETY: a valid GUID; the set is destroyed below.
    let set = unsafe {
        SetupDiGetClassDevsW(
            &COMPORT_IFACE,
            std::ptr::null(),
            0,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if set == INVALID {
        return 0;
    }
    let mut n = 0;
    loop {
        let mut d = IfaceData {
            size: std::mem::size_of::<IfaceData>() as u32,
            class: COMPORT_IFACE,
            flags: 0,
            reserved: 0,
        };
        // SAFETY: d.size set.
        if unsafe {
            SetupDiEnumDeviceInterfaces(set, std::ptr::null_mut(), &COMPORT_IFACE, n, &mut d)
        } == 0
        {
            break;
        }
        n += 1;
    }
    // SAFETY: set from SetupDiGetClassDevsW.
    unsafe { SetupDiDestroyDeviceInfoList(set) };
    n
}

fn open(path: &str) -> Result<Handle, u32> {
    // SAFETY: NUL-terminated name; no security attributes or template.
    let h = unsafe {
        CreateFileW(
            wz(path).as_ptr(),
            GENERIC_RW,
            0,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            0,
        )
    };
    if h == INVALID {
        // SAFETY: GetLastError takes no arguments; it reads this thread's last error.
        Err(unsafe { GetLastError() })
    } else {
        Ok(h)
    }
}

fn write_all(h: Handle, b: &[u8]) -> bool {
    let mut n = 0u32;
    // SAFETY: b valid for its length.
    let ok = unsafe { WriteFile(h, b.as_ptr(), b.len() as u32, &mut n, std::ptr::null_mut()) };
    ok != 0 && n as usize == b.len()
}

/// Read until `want` bytes or a read returns nothing (timeouts end it).
fn read_n(h: Handle, want: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(want);
    while out.len() < want {
        let mut buf = [0u8; 512];
        let mut n = 0u32;
        let take = (want - out.len()).min(buf.len()) as u32;
        // SAFETY: buf valid for take bytes.
        if unsafe { ReadFile(h, buf.as_mut_ptr(), take, &mut n, std::ptr::null_mut()) } == 0
            || n == 0
        {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    out
}

/// Read one `\n`-terminated line (at most 200 bytes).
fn read_line(h: Handle) -> String {
    let mut out = Vec::new();
    while out.len() < 200 {
        let b = read_n(h, 1);
        if b.is_empty() || b[0] == b'\n' {
            break;
        }
        out.push(b[0]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn set_dcb(h: Handle, baud: u32, parity: u8, stop: u8) -> Result<Dcb, u32> {
    let mut d = Dcb {
        len: std::mem::size_of::<Dcb>() as u32,
        ..Dcb::default()
    };
    // SAFETY: d.len set.
    if unsafe { GetCommState(h, &mut d) } == 0 {
        // SAFETY: plain call.
        return Err(unsafe { GetLastError() });
    }
    d.baud = baud;
    d.byte_size = 8;
    d.parity = parity;
    d.stop_bits = stop;
    d.flags = FLAGS_BINARY_DTR_RTS | if parity != NOPARITY { 2 } else { 0 };
    // SAFETY: a complete DCB.
    if unsafe { SetCommState(h, &d) } == 0 {
        // SAFETY: plain call.
        return Err(unsafe { GetLastError() });
    }
    let mut back = Dcb {
        len: std::mem::size_of::<Dcb>() as u32,
        ..Dcb::default()
    };
    // SAFETY: back.len set.
    if unsafe { GetCommState(h, &mut back) } == 0 {
        // SAFETY: plain call.
        return Err(unsafe { GetLastError() });
    }
    Ok(back)
}

/// `--serial-enum <COMn> <out>`: only the enumeration steps (the 32-bit build runs this,
/// as a 32-bit Delphi app does).
pub fn run_enum(com: &str, out_path: &str) -> i32 {
    let mut log = Log {
        lines: vec![],
        fails: 0,
    };
    enumerate(&mut log, com);
    finish(&log, out_path)
}

/// Enumeration, as Windows apps do it: SERIALCOMM, QueryDosDevice, SetupAPI, WMI.
fn enumerate(log: &mut Log, com: &str) {
    let n: u32 = com.trim_start_matches("COM").parse().unwrap_or(0);
    let sc = serialcomm();
    log.check(
        sc.iter()
            .any(|(k, v)| v == com && *k == format!("\\Device\\Serial{}", n.wrapping_sub(1))),
        "serialcomm",
        format!("{sc:?}"),
    );
    let target = query_dos_device(Some(com));
    log.check(
        target
            .first()
            .is_some_and(|t| t.starts_with("\\Device\\Serial")),
        "querydosdevice",
        format!("{com} -> {target:?}"),
    );
    let all = query_dos_device(None);
    log.check(
        all.iter().any(|d| d.eq_ignore_ascii_case(com)),
        "querydosdevice-list",
        format!(
            "{} names, COM*: {:?}",
            all.len(),
            all.iter()
                .filter(|d| d.to_ascii_uppercase().starts_with("COM"))
                .collect::<Vec<_>>()
        ),
    );
    let ports = setupapi_ports();
    log.check(
        ports
            .iter()
            .any(|(p, f, _, _)| p == com && f.ends_with(&format!("({com})"))),
        "setupapi-ports",
        format!("{ports:?}"),
    );
    let instance = ports
        .iter()
        .find(|(p, ..)| p == com)
        .map(|(_, _, i, _)| i.clone())
        .unwrap_or_default();
    wmi_checks(log, com, &instance);
    let ifaces = comport_interfaces();
    log.check(
        ifaces >= 1,
        "setupapi-comport-interface",
        format!("{ifaces}"),
    );
    match open("\\\\.\\COM199") {
        Ok(h) => {
            // SAFETY: h is open.
            unsafe { CloseHandle(h) };
            log.check(false, "not-attached-com", "COM199 opened");
        }
        Err(e) => {
            log.check(
                e == 2 || e == 3,
                "not-attached-com",
                format!("COM199: error {e}"),
            );
        }
    }
}

/// WMI, the three ways (wmi.rs): each must list `com` with Windows' names, and agree with
/// SetupAPI's instance id. `<step> absent` lines when nothing lists it (after a detach).
fn wmi_checks(log: &mut Log, com: &str, instance: &str) {
    use crate::wmi;
    wmi::init();
    let tag = format!("({com})");
    let pnp_props = [
        "Name",
        "Caption",
        "PNPDeviceID",
        "DeviceID",
        "ClassGuid",
        "Service",
    ];
    let checks: [(&str, Result<wmi::Rows, String>); 3] = [
        (
            "wmi-pnpentity",
            wmi::wbem_query("root\\cimv2", wmi::PNP_PORTS, &pnp_props),
        ),
        (
            "wmi-scripting-pnpentity",
            wmi::swbem_query(
                "root\\cimv2",
                wmi::PNP_PORTS,
                &["Caption", "Name", "PNPDeviceID"],
            ),
        ),
        (
            "wmi-moniker-pnpentity",
            wmi::moniker_query("root\\CIMV2", wmi::PNP_PORTS, &["Caption"]),
        ),
    ];
    for (step, r) in checks {
        match r {
            Ok(rows) => {
                let hit = rows.iter().find(|r| wmi::get(r, "Caption").ends_with(&tag));
                let id_ok = hit.is_some_and(|r| {
                    let id = wmi::get(r, "PNPDeviceID");
                    !r.iter().any(|(k, _)| k == "PNPDeviceID") || id.eq_ignore_ascii_case(instance)
                });
                if hit.is_none() && instance.is_empty() {
                    log.check(false, step, format!("absent: {}", wmi::show(&rows)));
                } else {
                    log.check(hit.is_some() && id_ok, step, wmi::show(&rows));
                }
            }
            Err(e) => {
                log.check(false, step, e);
            }
        }
    }
    let sp_props = [
        "DeviceID",
        "Name",
        "Caption",
        "PNPDeviceID",
        "ProviderType",
        "MaxBaudRate",
        "Status",
    ];
    let q = format!("SELECT * FROM Win32_SerialPort WHERE DeviceID=\"{com}\"");
    for (step, r) in [
        (
            "wmi-serialport",
            wmi::wbem_query("root\\cimv2", &q, &sp_props),
        ),
        (
            "wmi-scripting-serialport",
            wmi::swbem_query("root\\cimv2", &q, &sp_props),
        ),
    ] {
        match r {
            Ok(rows) => {
                let ok = rows.len() == 1
                    && wmi::get(&rows[0], "Name").ends_with(&tag)
                    && wmi::get(&rows[0], "PNPDeviceID").eq_ignore_ascii_case(instance)
                    && wmi::get(&rows[0], "ProviderType") == "RS232 Serial Port";
                let detail = if rows.is_empty() {
                    "absent".to_string()
                } else {
                    wmi::show(&rows)
                };
                log.check(ok, step, detail);
            }
            Err(e) => {
                log.check(false, step, e);
            }
        }
    }
    match wmi::wbem_query(
        "root\\WMI",
        "SELECT * FROM MSSerial_PortName",
        &["PortName", "InstanceName", "Active"],
    ) {
        Ok(rows) => {
            let ok = rows.iter().any(|r| {
                wmi::get(r, "PortName") == com
                    && wmi::get(r, "InstanceName").eq_ignore_ascii_case(&format!("{instance}_0"))
                    && wmi::get(r, "Active") == "True"
            });
            let detail = if rows.is_empty() {
                "absent".to_string()
            } else {
                wmi::show(&rows)
            };
            log.check(ok, "wmi-msserial-portname", detail);
        }
        Err(e) => {
            log.check(false, "wmi-msserial-portname", e);
        }
    }
}

pub fn run(com: &str, out_path: &str, denied: Option<&str>) -> i32 {
    let mut log = Log {
        lines: vec![],
        fails: 0,
    };
    // 1. Enumeration.
    enumerate(&mut log, com);

    // 2. Open and configure.
    let h = match open(&format!("\\\\.\\{com}")) {
        Ok(h) => {
            log.check(true, "open", com);
            h
        }
        Err(e) => {
            log.check(false, "open", format!("{com}: error {e}"));
            return finish(&log, out_path);
        }
    };
    let t = Timeouts {
        read_interval: 0,
        read_multiplier: 0,
        read_constant: 5000,
        write_multiplier: 0,
        write_constant: 5000,
    };
    // SAFETY: a complete struct.
    let ok = unsafe { SetCommTimeouts(h, &t) } != 0;
    let mut back = Timeouts::default();
    // SAFETY: back writable.
    let ok = ok && unsafe { GetCommTimeouts(h, &mut back) } != 0 && back.read_constant == 5000;
    log.check(
        ok,
        "timeouts",
        format!("read constant {}", back.read_constant),
    );
    // SAFETY: plain call.
    log.check(
        unsafe { PurgeComm(h, PURGE_RXCLEAR | PURGE_TXCLEAR) } != 0,
        "purge",
        "",
    );

    // A rate Darwin's termios does not name (engine patch 0022), then a standard one.
    for (baud, parity, stop, want) in [
        (250_000u32, NOPARITY, ONESTOPBIT, "250000 cs8"),
        (
            19_200,
            ODDPARITY,
            TWOSTOPBITS,
            "19200 cs8 parenb parodd cstopb",
        ),
    ] {
        match set_dcb(h, baud, parity, stop) {
            Ok(d) => {
                log.check(
                    d.baud == baud && d.parity == parity && d.stop_bits == stop && d.byte_size == 8,
                    "dcb",
                    format!(
                        "set {baud}/{parity}/{stop}, read back {}/{}/{}/{}",
                        d.baud, d.parity, d.stop_bits, d.byte_size
                    ),
                );
            }
            Err(e) => {
                log.check(false, "dcb", format!("{baud}: error {e}"));
                continue;
            }
        }
        // The host answers with the termios it sees on its side.
        let hello = format!("HELLO {baud}\n");
        log.check(write_all(h, hello.as_bytes()), "write", hello.trim());
        let reply = read_line(h);
        log.check(
            reply.starts_with("ACK ") && reply.contains(want),
            "host-termios",
            format!("want {want:?}, host said {reply:?}"),
        );
    }

    // 3. Modem lines and escape functions (a pty has no lines: status 0, changes accepted).
    let mut stat = 0xffu32;
    // SAFETY: stat writable.
    let ok = unsafe { GetCommModemStatus(h, &mut stat) } != 0;
    // SAFETY: plain call.
    let err = if ok { 0 } else { unsafe { GetLastError() } };
    log.check(ok, "modem-status", format!("{stat:#x} (error {err})"));
    for (f, name) in [
        (SETDTR, "SETDTR"),
        (CLRDTR, "CLRDTR"),
        (SETRTS, "SETRTS"),
        (CLRRTS, "CLRRTS"),
    ] {
        // SAFETY: plain call.
        let ok = unsafe { EscapeCommFunction(h, f) } != 0;
        // SAFETY: plain call.
        let err = if ok { 0 } else { unsafe { GetLastError() } };
        log.check(ok, "escape", format!("{name} (error {err})"));
    }

    // 4. Binary data both ways, exact.
    let up: Vec<u8> = (0..=255u8).collect();
    log.check(
        write_all(h, b"DATA 256\n") && write_all(h, &up),
        "write-binary",
        "256 bytes 0..255",
    );
    let down = read_n(h, 256);
    let want: Vec<u8> = (0..=255u8).rev().collect();
    log.check(
        down == want,
        "read-binary",
        format!("{} bytes, exact: {}", down.len(), down == want),
    );
    let reply = read_line(h);
    log.check(
        reply == "ACK DATA 256 exact",
        "host-data",
        format!("{reply:?}"),
    );

    // 5. A read with nothing pending ends at the total timeout.
    let t = Timeouts {
        read_interval: 0,
        read_multiplier: 0,
        read_constant: 300,
        write_multiplier: 0,
        write_constant: 0,
    };
    // SAFETY: a complete struct.
    unsafe { SetCommTimeouts(h, &t) };
    // SAFETY: plain call.
    let t0 = unsafe { GetTickCount() };
    let got = read_n(h, 16);
    // SAFETY: plain call.
    let ms = unsafe { GetTickCount() }.wrapping_sub(t0);
    log.check(
        got.is_empty() && (250..3000).contains(&ms),
        "read-timeout",
        format!("{} bytes after {ms} ms", got.len()),
    );
    log.check(write_all(h, b"BYE\n"), "bye", "");
    // SAFETY: h is open.
    unsafe { CloseHandle(h) };

    // 6. A device node that is not attached: the sandbox refuses it.
    if let Some(d) = denied {
        match open(d) {
            Ok(h) => {
                // SAFETY: h is open.
                unsafe { CloseHandle(h) };
                log.check(false, "not-attached-node", format!("{d} opened"));
            }
            Err(e) => {
                log.check(e == 5, "not-attached-node", format!("{d}: error {e}"));
            }
        }
    }
    finish(&log, out_path)
}

fn finish(log: &Log, out: &str) -> i32 {
    let mut text = log.lines.join("\n");
    text.push('\n');
    let _ = std::fs::write(out, text);
    log.fails
}
