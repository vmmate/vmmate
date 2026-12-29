//! Serial ports for Windows apps.
//!
//! **Host side.** macOS serial devices come from the IORegistry: every `IOSerialBSDClient`
//! (its callout node `/dev/cu.*`) with the vendor/product ids, serial number, names and
//! interface of the nearest USB ancestor and its driver's class. Listing reads the registry
//! only: no device node is opened, probed or written. A Terminal session (`/dev/ttysNNN`) is
//! refused; only this crate's unit tests can turn it on, as their fake device.
//!
//! **Who.** Only the person attaches a device. A controller that serves an agent refuses
//! `serial_attach` and gives no environment a device, also not one the person attached; a saved
//! device without the person's mark ([`SerialPort::by_person`]) is given to nobody.
//!
//! **Per environment.** Nothing is attached by default. `serial_attach` attaches one device
//! (explicit opt-in per device); its COM number is stable per device identity (USB vendor,
//! product, serial number and interface, or the USB location when there is no serial
//! number) and is kept in the environment's record, so the same adapter is the same COMn
//! every time, also after a detach.
//!
//! **Engine side**, the way Wine finds ports (dlls/mountmgr.sys/device.c,
//! dlls/ntdll/unix/file.c), written offline into the stopped environment:
//! - `dosdevices/comN -> /dev/cu.*`: `CreateFile("\\.\COMn")` resolves `\??\COMn` through
//!   dosdevices; wineserver opens the node, sees a tty (`tcgetattr`) and serves the serial
//!   ioctls (ntdll/unix/serial.c, bridged to Rust by engine patch 0022);
//! - `HKLM\Software\Wine\Ports` `"COMn"="/dev/cu.*"`: Wine's mountmgr (lean/wine services)
//!   and vmmate-svchost (rust services) publish it as `HKLM\HARDWARE\DEVICEMAP\SERIALCOMM`
//!   (`\Device\Serial<n-1>` = `COMn`) and the `\??\COMn` object link (`QueryDosDevice`);
//! - a Ports-class device instance under `Enum` (FriendlyName "USB Serial Port (COMn)",
//!   hardware ids with VID/PID, `Device Parameters\PortName`) and its
//!   `GUID_DEVINTERFACE_COMPORT` interface: what SetupAPI enumeration finds, and WMI's
//!   `Win32_PnPEntity` (Name/Caption = FriendlyName, engine patch 0031);
//! - WMI rows computed here, `HKLM\Software\Wine\Vmmate\Wmi\<class>\<row>` (one value per
//!   property): `Win32_SerialPort` and `MSSerial_PortName` (root\WMI), served by engine
//!   patch 0031's registry-backed wbemprox tables.
//!
//! **Sandbox.** The profile allows read, write and ioctl on exactly the attached device nodes
//! present when a process is spawned (policy.rs, `ProfileSpec::devices`); every other node
//! under /dev stays denied (self-test "serial: ..." probes).

use std::ffi::{CStr, OsStr, c_char, c_void};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};

/// First COM number handed out: Windows keeps COM1/COM2 for built-in ports and gives
/// USB adapters COM3 and up.
pub const FIRST_AUTO_COM: u16 = 3;
/// Windows' highest COM number.
pub const MAX_COM: u16 = 255;

/// `{4D36E978-E325-11CE-BFC1-08002BE10318}`, the Ports (COM & LPT) device setup class.
const CLASS_PORTS: &str = "{4D36E978-E325-11CE-BFC1-08002BE10318}";
/// `GUID_DEVINTERFACE_COMPORT`.
const IFACE_COMPORT: &str = "{86e0d1e0-8089-11d0-9ce4-08a0c9e7ae4e}";
/// Value naming the registry keys this module wrote (removed and rewritten on every change).
const MARKER: &str = "VmmateSerial";
const ENUM_ROOT: &str = "System\\ControlSet001\\Enum\\";
const CLASSES_ROOT: &str = "System\\ControlSet001\\Control\\DeviceClasses\\";
const PORTS_KEY: &str = "Software\\Wine\\Ports";
/// WMI rows this module computes, one key per row and one value per property; engine
/// patch 0031 (wbemprox) serves `HKLM\Software\Wine\Vmmate\Wmi\<class>\<row>` as that class.
const WMI_ROOT: &str = "Software\\Wine\\Vmmate\\Wmi\\";
const COMPUTER_NAME_KEY: &str = "System\\ControlSet001\\Control\\ComputerName\\ComputerName";

// ---------------------------------------------------------------------------------------
// Device paths

/// Whether `p` may ever be a serial device in a profile: a callout node `/dev/cu.<name>`
/// or a pseudo-terminal slave `/dev/ttys<digits>`. Raw disks, `/dev/tty.*` dial-in nodes
/// (whose open blocks until carrier), `..` and everything else are refused. The profile
/// renderer checks this again (policy.rs).
pub fn device_path_allowed(p: &str) -> bool {
    if let Some(name) = p.strip_prefix("/dev/cu.") {
        return !name.is_empty()
            && name.len() <= 64
            && name != "."
            && !name.contains("..")
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    }
    if let Some(n) = p.strip_prefix("/dev/ttys") {
        return (1..=6).contains(&n.len()) && n.chars().all(|c| c.is_ascii_digit());
    }
    false
}

fn is_pty_path(p: &str) -> bool {
    p.starts_with("/dev/ttys") && device_path_allowed(p)
}

#[cfg(not(test))]
fn pty_allowed() -> bool {
    false
}

#[cfg(test)]
thread_local! {
    static PTY_ALLOWED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn pty_allowed() -> bool {
    PTY_ALLOWED.get()
}

/// Lets this test's thread use a pty slave as a fake device until the value is dropped.
#[cfg(test)]
pub(crate) struct AllowPty;

#[cfg(test)]
impl AllowPty {
    pub(crate) fn new() -> Self {
        PTY_ALLOWED.set(true);
        AllowPty
    }
}

#[cfg(test)]
impl Drop for AllowPty {
    fn drop(&mut self) {
        PTY_ALLOWED.set(false);
    }
}

/// A pty slave as the unit tests' fake device: a character device owned by this user. Refused
/// everywhere else, for a new attachment and for a saved one.
fn pty_device(path: &str) -> Option<HostDevice> {
    if !pty_allowed() || !is_pty_path(path) {
        return None;
    }
    let m = std::fs::metadata(path).ok()?;
    // SAFETY: getuid cannot fail.
    if !m.file_type().is_char_device() || m.uid() != unsafe { libc::getuid() } {
        return None;
    }
    Some(HostDevice {
        path: path.to_string(),
        dialin: None,
        kind: "pty",
        identity: format!("pty:{path}"),
        name: path.trim_start_matches("/dev/").to_string(),
        vendor_id: None,
        product_id: None,
        serial_number: None,
        vendor: None,
        product: None,
        interface: None,
        location_id: None,
        driver: None,
    })
}

// ---------------------------------------------------------------------------------------
// Host enumeration (IORegistry)

/// One serial device of this Mac.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HostDevice {
    /// Callout node, `/dev/cu.*` (what a Windows app gets as COMn).
    pub path: String,
    /// Dial-in node, `/dev/tty.*` (never used: its open waits for carrier detect).
    pub dialin: Option<String>,
    /// `usb`, `bluetooth`, `pty` or `other`.
    pub kind: &'static str,
    /// Stable identity the COM number is kept under (see module docs).
    pub identity: String,
    /// `IOTTYBaseName` + `IOTTYSuffix` (e.g. `usbserial-A10KXYZA`).
    pub name: String,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub serial_number: Option<String>,
    pub vendor: Option<String>,
    pub product: Option<String>,
    /// USB interface number (multi-port adapters: one node per interface).
    pub interface: Option<u8>,
    pub location_id: Option<u32>,
    /// IOKit class of the serial driver (`AppleUSBFTDI`, `AppleUSBACMData`, ...).
    pub driver: Option<String>,
}

type CFTypeRef = *const c_void;
type IoObject = u32;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        len: isize,
        enc: u32,
        external: bool,
    ) -> CFTypeRef;
    fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, len: isize, enc: u32) -> bool;
    fn CFGetTypeID(t: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(n: CFTypeRef, ty: isize, out: *mut c_void) -> bool;
    fn CFRelease(t: CFTypeRef);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFTypeRef;
    fn IOServiceGetMatchingServices(main: u32, matching: CFTypeRef, it: *mut IoObject) -> i32;
    fn IOIteratorNext(it: IoObject) -> IoObject;
    fn IOObjectRelease(o: IoObject) -> i32;
    fn IOObjectGetClass(o: IoObject, name: *mut c_char) -> i32;
    fn IORegistryEntryCreateCFProperty(
        e: IoObject,
        key: CFTypeRef,
        alloc: CFTypeRef,
        opts: u32,
    ) -> CFTypeRef;
    fn IORegistryEntrySearchCFProperty(
        e: IoObject,
        plane: *const c_char,
        key: CFTypeRef,
        alloc: CFTypeRef,
        opts: u32,
    ) -> CFTypeRef;
    fn IORegistryEntryGetParentEntry(
        e: IoObject,
        plane: *const c_char,
        parent: *mut IoObject,
    ) -> i32;
}

const UTF8: u32 = 0x0800_0100;
const CF_NUMBER_SINT64: isize = 4;
const ITERATE_RECURSIVELY: u32 = 1;
const ITERATE_PARENTS: u32 = 2;

/// An owned CF object (released on drop).
struct Cf(CFTypeRef);
impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: an owned (Create/Copy rule) CF object, released once.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cfstr(s: &str) -> Cf {
    // SAFETY: bytes/len describe a valid UTF-8 buffer; the result is owned.
    Cf(unsafe {
        CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, false)
    })
}

fn cf_string(v: &Cf) -> Option<String> {
    // SAFETY: v.0 is a live CF object; type ids are plain queries.
    if v.0.is_null() || unsafe { CFGetTypeID(v.0) != CFStringGetTypeID() } {
        return None;
    }
    let mut buf = [0 as c_char; 512];
    // SAFETY: buf is writable for its length; v.0 is a CFString.
    if !unsafe { CFStringGetCString(v.0, buf.as_mut_ptr(), buf.len() as isize, UTF8) } {
        return None;
    }
    // SAFETY: CFStringGetCString NUL-terminated buf.
    Some(
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned(),
    )
}

fn cf_i64(v: &Cf) -> Option<i64> {
    // SAFETY: as cf_string.
    if v.0.is_null() || unsafe { CFGetTypeID(v.0) != CFNumberGetTypeID() } {
        return None;
    }
    let mut out = 0i64;
    // SAFETY: out is a valid i64 for kCFNumberSInt64Type.
    unsafe { CFNumberGetValue(v.0, CF_NUMBER_SINT64, (&raw mut out).cast()) }.then_some(out)
}

const PLANE: &CStr = c"IOService";

fn prop(e: IoObject, key: &str) -> Cf {
    let k = cfstr(key);
    // SAFETY: e is a live registry entry, k a CFString; the result is owned.
    Cf(unsafe { IORegistryEntryCreateCFProperty(e, k.0, std::ptr::null(), 0) })
}

/// `key` on `e` or its nearest ancestor that has it (in the service plane).
fn search(e: IoObject, key: &str) -> Cf {
    let k = cfstr(key);
    // SAFETY: as prop; plane is a NUL-terminated string.
    Cf(unsafe {
        IORegistryEntrySearchCFProperty(
            e,
            PLANE.as_ptr(),
            k.0,
            std::ptr::null(),
            ITERATE_RECURSIVELY | ITERATE_PARENTS,
        )
    })
}

fn class_of(e: IoObject) -> Option<String> {
    let mut name = [0 as c_char; 128];
    // SAFETY: io_name_t is 128 bytes.
    if unsafe { IOObjectGetClass(e, name.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: IOObjectGetClass NUL-terminated it.
    Some(
        unsafe { CStr::from_ptr(name.as_ptr()) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// Printable ASCII, trimmed, at most 64 characters (device-supplied strings).
fn clean(s: Option<String>) -> Option<String> {
    let s: String = s?
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(64)
        .collect();
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Every serial device of this Mac, sorted by path. Reads the IORegistry only.
pub fn host_devices() -> Vec<HostDevice> {
    let mut out = Vec::new();
    // SAFETY: a NUL-terminated class name; the dictionary is consumed by the next call.
    let matching = unsafe { IOServiceMatching(c"IOSerialBSDClient".as_ptr()) };
    if matching.is_null() {
        return out;
    }
    let mut it: IoObject = 0;
    // SAFETY: matching is consumed; it receives an iterator we release.
    if unsafe { IOServiceGetMatchingServices(0, matching, &mut it) } != 0 {
        return out;
    }
    loop {
        // SAFETY: it is a live iterator.
        let e = unsafe { IOIteratorNext(it) };
        if e == 0 {
            break;
        }
        if let Some(d) = describe(e) {
            out.push(d);
        }
        // SAFETY: e came from IOIteratorNext and is released once.
        unsafe { IOObjectRelease(e) };
    }
    // SAFETY: released once.
    unsafe { IOObjectRelease(it) };
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn describe(e: IoObject) -> Option<HostDevice> {
    let path = cf_string(&prop(e, "IOCalloutDevice"))?;
    if !device_path_allowed(&path) {
        return None;
    }
    let dialin = cf_string(&prop(e, "IODialinDevice"));
    let base = cf_string(&prop(e, "IOTTYBaseName")).unwrap_or_default();
    let suffix = cf_string(&prop(e, "IOTTYSuffix")).unwrap_or_default();
    let vendor_id = cf_i64(&search(e, "idVendor")).and_then(|v| u16::try_from(v).ok());
    let product_id = cf_i64(&search(e, "idProduct")).and_then(|v| u16::try_from(v).ok());
    let usb = vendor_id.is_some() && product_id.is_some();
    let (serial_number, vendor, product, interface, location_id) = if usb {
        (
            clean(cf_string(&search(e, "USB Serial Number"))),
            clean(cf_string(&search(e, "USB Vendor Name"))),
            clean(cf_string(&search(e, "USB Product Name"))),
            cf_i64(&search(e, "bInterfaceNumber")).and_then(|v| u8::try_from(v).ok()),
            cf_i64(&search(e, "locationID")).and_then(|v| u32::try_from(v).ok()),
        )
    } else {
        (None, None, None, None, None)
    };
    let mut parent: IoObject = 0;
    // SAFETY: e is live; parent receives a retained object we release.
    let driver = if unsafe { IORegistryEntryGetParentEntry(e, PLANE.as_ptr(), &mut parent) } == 0 {
        let c = class_of(parent);
        // SAFETY: released once.
        unsafe { IOObjectRelease(parent) };
        c
    } else {
        None
    };
    let name = format!("{base}{suffix}");
    let kind = if usb {
        "usb"
    } else if name.to_ascii_lowercase().contains("bluetooth") {
        "bluetooth"
    } else {
        "other"
    };
    let mut d = HostDevice {
        path,
        dialin,
        kind,
        identity: String::new(),
        name,
        vendor_id,
        product_id,
        serial_number,
        vendor,
        product,
        interface,
        location_id,
        driver,
    };
    d.identity = identity(&d);
    Some(d)
}

/// The identity a COM number is kept under: USB devices by vendor, product, serial number
/// (else USB location) and interface; everything else by its node.
pub fn identity(d: &HostDevice) -> String {
    match (d.vendor_id, d.product_id) {
        (Some(v), Some(p)) => {
            let unit = match (&d.serial_number, d.location_id) {
                (Some(s), _) => format!("sn={s}"),
                (None, Some(l)) => format!("loc={l:08x}"),
                (None, None) => format!("node={}", d.path),
            };
            let iface = d.interface.map(|i| format!(":if={i}")).unwrap_or_default();
            format!("usb:{v:04x}:{p:04x}:{unit}{iface}")
        }
        _ if d.kind == "pty" => format!("pty:{}", d.path),
        _ => format!("dev:{}", d.path),
    }
}

/// Find a device by identity or node (`/dev/cu.*`, its `/dev/tty.*` twin; in unit tests a pty
/// slave).
pub fn find_device(devices: &[HostDevice], key: &str) -> Option<HostDevice> {
    devices
        .iter()
        .find(|d| d.identity == key || d.path == key || d.dialin.as_deref() == Some(key))
        .cloned()
        .or_else(|| pty_device(key))
        .or_else(|| key.strip_prefix("pty:").and_then(pty_device))
}

// ---------------------------------------------------------------------------------------
// Per-environment state

/// A device known to an environment (kept in its record). `attached` false: detached, but
/// its COM number stays reserved so it comes back as the same port.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SerialPort {
    pub identity: String,
    pub com: u16,
    pub attached: bool,
    /// The person attached it. A record without this mark is not given to the environment.
    #[serde(default)]
    pub by_person: bool,
    /// Node the device had when last seen.
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub vendor_id: Option<u16>,
    #[serde(default)]
    pub product_id: Option<u16>,
    #[serde(default)]
    pub serial_number: Option<String>,
    #[serde(default)]
    pub interface: Option<u8>,
    #[serde(default)]
    pub vendor: Option<String>,
    #[serde(default)]
    pub product: Option<String>,
}

impl SerialPort {
    fn from_device(d: &HostDevice, com: u16) -> Self {
        let mut p = SerialPort {
            identity: d.identity.clone(),
            com,
            attached: true,
            by_person: true,
            path: String::new(),
            kind: String::new(),
            vendor_id: None,
            product_id: None,
            serial_number: None,
            interface: None,
            vendor: None,
            product: None,
        };
        p.update(d);
        p
    }

    /// Attached, and by the person.
    fn in_use(&self) -> bool {
        self.attached && self.by_person
    }

    fn update(&mut self, d: &HostDevice) {
        self.path = d.path.clone();
        self.kind = d.kind.to_string();
        self.vendor_id = d.vendor_id;
        self.product_id = d.product_id;
        self.serial_number = d.serial_number.clone();
        self.interface = d.interface;
        self.vendor = d.vendor.clone();
        self.product = d.product.clone();
    }
}

/// The person attaches `d` to an environment's ports: its existing number, the requested one, or the
/// lowest free number from COM3. A requested number held by another attached device is
/// refused; one only reserved by a detached device is taken over (that device gets a new
/// number when it is attached again).
pub fn attach(ports: &mut Vec<SerialPort>, d: &HostDevice, com: Option<u16>) -> Result<u16> {
    if let Some(n) = com
        && !(1..=MAX_COM).contains(&n)
    {
        return Err(Error::InvalidArgument(format!(
            "com must be 1..={MAX_COM}, got {n}"
        )));
    }
    if let Some(n) = com
        && let Some(other) = ports
            .iter()
            .find(|p| p.com == n && p.identity != d.identity)
    {
        if other.in_use() {
            return Err(Error::Busy(format!(
                "COM{n} is attached to {} ({}); detach it first or choose another number",
                other.identity, other.path
            )));
        }
        let taken = other.identity.clone();
        ports.retain(|p| p.identity != taken);
    }
    if let Some(p) = ports.iter_mut().find(|p| p.identity == d.identity) {
        p.attached = true;
        p.by_person = true;
        if let Some(n) = com {
            p.com = n;
        }
        p.update(d);
        return Ok(p.com);
    }
    let n = match com {
        Some(n) => n,
        None => (FIRST_AUTO_COM..=MAX_COM)
            .find(|n| ports.iter().all(|p| p.com != *n))
            .ok_or_else(|| Error::Busy("every COM number 3..=255 is in use".into()))?,
    };
    ports.push(SerialPort::from_device(d, n));
    ports.sort_by_key(|p| p.com);
    Ok(n)
}

/// Detach by identity, node or `COMn`. Returns the port (its number stays reserved).
pub fn detach(ports: &mut [SerialPort], key: &str) -> Result<SerialPort> {
    let com = key
        .strip_prefix("COM")
        .or_else(|| key.strip_prefix("com"))
        .and_then(|n| n.parse::<u16>().ok());
    let p = ports
        .iter_mut()
        .find(|p| p.identity == key || p.path == key || Some(p.com) == com)
        .ok_or_else(|| Error::NotFound(format!("serial device {key:?} in this environment")))?;
    p.attached = false;
    Ok(p.clone())
}

/// An attached port whose device is present now: what the environment gets.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub com: u16,
    /// Node now (`/dev/cu.*` or a pty slave).
    pub path: String,
    pub port: SerialPort,
}

/// The attached ports present on this Mac now (by identity; the node may have changed),
/// updating each one's last-seen facts. Absent devices are left out (no COMn this session).
pub fn resolve(ports: &mut [SerialPort], devices: &[HostDevice]) -> Vec<Resolved> {
    let mut out = Vec::new();
    for p in ports.iter_mut().filter(|p| p.in_use()) {
        let found = if p.identity.starts_with("pty:") {
            pty_device(p.identity.trim_start_matches("pty:"))
        } else {
            devices.iter().find(|d| d.identity == p.identity).cloned()
        };
        if let Some(d) = found {
            p.update(&d);
            out.push(Resolved {
                com: p.com,
                path: d.path.clone(),
                port: p.clone(),
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Engine side: dosdevices links and registry

/// `comN` (any case) -> N.
fn com_link_number(name: &str) -> Option<u16> {
    let n = name
        .get(..3)?
        .eq_ignore_ascii_case("com")
        .then(|| &name[3..])?;
    if n.is_empty() || n.len() > 3 || !n.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// Make `dosdevices/comN` exactly the resolved ports: links to their nodes; every other
/// `comN` entry (a stale link, or anything the guest put there) is removed. Runs
/// unconfined on a stopped or running environment (filesystem only). Returns the links.
///
/// A running guest can swap `dosdevices` for a link while this runs (a run joined to a live app
/// does no link walk first). So `dosdevices` is opened once without following a link
/// (`O_DIRECTORY | O_NOFOLLOW`) and every listing, removal and creation is relative to that
/// descriptor: nothing outside the environment is listed or written, whatever is swapped in.
pub fn apply_links(env_dir: &Path, ports: &[Resolved]) -> Result<Vec<String>> {
    let dd = env_dir.join("dosdevices");
    // No parent check: `dosdevices` is `env_dir`'s direct child, so its only component is the
    // last one, which `open_dir` opens with O_NOFOLLOW. `env_dir` itself is the controller's.
    let dir = match at::open_dir(&dd) {
        Ok(fd) => fd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            return Err(Error::PolicyViolation(format!(
                "{} is not a directory (a link or a file put there): serial ports are not linked",
                dd.display()
            )));
        }
        Err(e) => return Err(Error::io_path("open", &dd, e)),
    };
    for name in at::list(&dir).map_err(|e| Error::io_path("read_dir", &dd, e))? {
        // a name that is not UTF-8 is not `comN`: left alone
        let Some(name) = name.to_str().map(str::to_owned) else {
            continue;
        };
        let Some(n) = com_link_number(&name) else {
            continue;
        };
        let want = ports.iter().find(|r| r.com == n);
        let keep = name == format!("com{n}")
            && want
                .is_some_and(|r| at::read_link(&dir, &name).ok() == Some(PathBuf::from(&r.path)));
        if keep {
            continue;
        }
        let p = dd.join(&name);
        at::remove(&dir, OsStr::new(&name), 0).map_err(|e| Error::io_path("remove", &p, e))?;
    }
    let mut made = Vec::new();
    for r in ports {
        if !device_path_allowed(&r.path) {
            continue;
        }
        let name = format!("com{}", r.com);
        match at::symlink(&r.path, &dir, &name) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {} // kept above
            Err(e) => return Err(Error::io_path("symlink", &dd.join(&name), e)),
        }
        made.push(format!("com{} -> {}", r.com, r.path));
    }
    Ok(made)
}

/// Directory operations relative to an open directory, never following a link in the name.
mod at {
    use std::ffi::{CString, OsStr, OsString};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    fn cstr(s: &[u8]) -> io::Result<CString> {
        CString::new(s).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    fn check(rc: libc::c_int) -> io::Result<()> {
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Open `p` as a directory; a link in its last component fails (ELOOP), a file ENOTDIR.
    pub fn open_dir(p: &Path) -> io::Result<OwnedFd> {
        let c = cstr(p.as_os_str().as_bytes())?;
        // SAFETY: a NUL-terminated path; the returned descriptor is owned below.
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        check(fd)?;
        // SAFETY: fd was just opened and is owned by nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn open_sub(dir: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
        let c = cstr(name.as_bytes())?;
        // SAFETY: a valid directory descriptor and a NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        check(fd)?;
        // SAFETY: as in open_dir.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The names in `dir` (without `.` and `..`), as bytes: a name need not be UTF-8. A read
    /// error is an error, not the end of the listing (a short listing would leave entries behind).
    pub fn list(dir: &OwnedFd) -> io::Result<Vec<OsString>> {
        // fdopendir takes the descriptor over: give it a duplicate
        // SAFETY: dup of a valid descriptor.
        let d = unsafe { libc::dup(dir.as_raw_fd()) };
        check(d)?;
        // SAFETY: d is a fresh directory descriptor; on success the DIR owns it.
        let dp = unsafe { libc::fdopendir(d) };
        if dp.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: fdopendir failed, so d is still ours.
            unsafe { libc::close(d) };
            return Err(e);
        }
        // SAFETY: rewind to the start (a duplicate shares the offset).
        unsafe { libc::rewinddir(dp) };
        let r = collect(|| {
            // readdir returns null both at the end and on an error; only errno tells them apart,
            // so it is cleared first.
            // SAFETY: errno is this thread's.
            unsafe { *libc::__error() = 0 };
            // SAFETY: dp is a valid DIR until closedir below.
            let ent = unsafe { libc::readdir(dp) };
            if ent.is_null() {
                let e = io::Error::last_os_error();
                return match e.raw_os_error() {
                    Some(0) | None => Ok(None),
                    Some(_) => Err(e),
                };
            }
            // SAFETY: d_name is NUL-terminated within the entry readdir returned.
            let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
            Ok(Some(name.to_vec()))
        });
        // SAFETY: closes the DIR and its descriptor d.
        unsafe { libc::closedir(dp) };
        r
    }

    /// Drain `next` (one entry per call, `None` at the end) into names without `.` and `..`;
    /// the first error ends the listing as an error.
    pub(super) fn collect(
        mut next: impl FnMut() -> io::Result<Option<Vec<u8>>>,
    ) -> io::Result<Vec<OsString>> {
        let mut out = Vec::new();
        while let Some(name) = next()? {
            if name != b"." && name != b".." {
                out.push(OsString::from_vec(name));
            }
        }
        Ok(out)
    }

    fn is_dir_at(dir: &OwnedFd, name: &OsStr) -> io::Result<bool> {
        let c = cstr(name.as_bytes())?;
        // SAFETY: zeroed stat is a valid out-buffer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: valid descriptor, name and out-pointer.
        check(unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                c.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        Ok(st.st_mode & libc::S_IFMT == libc::S_IFDIR)
    }

    pub fn read_link(dir: &OwnedFd, name: &str) -> io::Result<PathBuf> {
        let c = cstr(name.as_bytes())?;
        let mut buf = vec![0u8; 4096];
        // SAFETY: valid descriptor and name; buf has buf.len() bytes.
        let n = unsafe {
            libc::readlinkat(
                dir.as_raw_fd(),
                c.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(n as usize);
        Ok(PathBuf::from(OsString::from_vec(buf)))
    }

    /// Remove `name` in `dir`: a file or link, or a directory with everything in it (each level
    /// opened without following links).
    /// Names are bytes: one that is not UTF-8 is removed like any other.
    pub fn remove(dir: &OwnedFd, name: &OsStr, depth: u32) -> io::Result<()> {
        let c = cstr(name.as_bytes())?;
        if is_dir_at(dir, name)? {
            if depth > 64 {
                return Err(io::Error::other("directory too deep"));
            }
            let sub = open_sub(dir, name)?;
            for n in list(&sub)? {
                remove(&sub, &n, depth + 1)?;
            }
            // SAFETY: valid descriptor and name.
            check(unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), libc::AT_REMOVEDIR) })
        } else {
            // SAFETY: as above.
            check(unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), 0) })
        }
    }

    /// Create the link `name` -> `target` in `dir` (EEXIST when something is there).
    pub fn symlink(target: &str, dir: &OwnedFd, name: &str) -> io::Result<()> {
        let t = cstr(target.as_bytes())?;
        let c = cstr(name.as_bytes())?;
        // SAFETY: NUL-terminated strings and a valid descriptor.
        check(unsafe { libc::symlinkat(t.as_ptr(), dir.as_raw_fd(), c.as_ptr()) })
    }
}

/// What one port looks like to SetupAPI.
#[derive(Debug, Clone, PartialEq)]
struct PnpIdentity {
    /// Device instance id, e.g. `FTDIBUS\VID_0403+PID_6001+A10KXYZA\0000`.
    instance: String,
    hardware_ids: Vec<String>,
    desc: &'static str,
    mfg: String,
    /// The Windows driver service of such a port (`FTSER2K` for FTDI's VCP driver, `usbser`
    /// for CDC-ACM, `Serial` for a plain port); WMI's `Win32_PnPEntity.Service`. No such
    /// service exists or starts here: nothing reads it to load a driver.
    service: &'static str,
}

fn id_chars(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(32)
        .collect()
}

fn pnp_identity(r: &Resolved) -> PnpIdentity {
    let p = &r.port;
    match (p.vendor_id, p.product_id) {
        // FTDI's VCP driver: FTDIBUS\VID_0403+PID_6001+<serial><channel letter>\0000.
        (Some(0x0403), Some(pid)) => {
            let sn = p.serial_number.as_deref().map(id_chars).unwrap_or_default();
            let unit = if sn.is_empty() {
                format!("VMMATE{}", r.com)
            } else {
                format!("{sn}{}", (b'A' + p.interface.unwrap_or(0).min(25)) as char)
            };
            PnpIdentity {
                instance: format!("FTDIBUS\\VID_0403+PID_{pid:04X}+{unit}\\0000"),
                hardware_ids: vec![
                    format!("FTDIBUS\\COMPORT&VID_0403&PID_{pid:04X}"),
                    "FTDIBUS\\COMPORT".into(),
                ],
                desc: "USB Serial Port",
                service: "FTSER2K",
                mfg: "FTDI".into(),
            }
        }
        (Some(vid), Some(pid)) => {
            let sn = p.serial_number.as_deref().map(id_chars).unwrap_or_default();
            let unit = if sn.is_empty() {
                format!("VMMATE{}", r.com)
            } else {
                sn
            };
            let mi = p
                .interface
                .filter(|i| *i > 0)
                .map(|i| format!("&MI_{i:02X}"))
                .unwrap_or_default();
            PnpIdentity {
                instance: format!("USB\\VID_{vid:04X}&PID_{pid:04X}{mi}\\{unit}"),
                hardware_ids: vec![format!("USB\\VID_{vid:04X}&PID_{pid:04X}{mi}")],
                desc: "USB Serial Device",
                service: "usbser",
                mfg: p
                    .vendor
                    .clone()
                    .unwrap_or_else(|| "(Standard port types)".into()),
            }
        }
        _ => PnpIdentity {
            instance: format!("ROOT\\PORTS\\{:04}", r.com),
            hardware_ids: vec!["*PNP0501".into()],
            desc: "Communications Port",
            service: "Serial",
            mfg: "(Standard port types)".into(),
        },
    }
}

/// .reg text of a string: printable ASCII only, `\` and `"` escaped.
fn reg_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            c if c.is_ascii_graphic() || c == ' ' => o.push(c),
            _ => o.push('?'),
        }
    }
    o.push('"');
    o
}

fn reg_key(path: &str) -> String {
    path.replace('\\', "\\\\")
}

fn reg_multi(items: &[String]) -> String {
    let mut o = String::from("str(7):\"");
    for i in items {
        let s = reg_str(i);
        o.push_str(&s[1..s.len() - 1]);
        o.push_str("\\0");
    }
    o.push('"');
    o
}

/// Now as wineserver's key times: (seconds since 1970, FILETIME).
fn times() -> (u64, u64) {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (
        d.as_secs(),
        116_444_736_000_000_000 + (d.as_nanos() / 100) as u64,
    )
}

/// The .reg blocks for the resolved ports (Enum instance + COM port interface).
fn pnp_blocks(ports: &[Resolved], (secs, ft): (u64, u64)) -> String {
    let mut o = String::new();
    let mut block = |key: &str, values: &[(String, String)]| {
        o.push_str(&format!("\n[{}] {secs}\n#time={ft:x}\n", reg_key(key)));
        for (n, v) in values {
            o.push_str(&format!("{}={v}\n", reg_str(n)));
        }
    };
    let m = |n: &str, v: String| (n.to_string(), v);
    for r in ports {
        let id = pnp_identity(r);
        let com = format!("COM{}", r.com);
        let inst = format!("{ENUM_ROOT}{}", id.instance);
        block(
            &inst,
            &[
                m("Class", reg_str("Ports")),
                m("ClassGUID", reg_str(CLASS_PORTS)),
                m("ConfigFlags", "dword:00000000".into()),
                m("DeviceDesc", reg_str(id.desc)),
                m("FriendlyName", reg_str(&format!("{} ({com})", id.desc))),
                m("HardwareID", reg_multi(&id.hardware_ids)),
                m("Mfg", reg_str(&id.mfg)),
                m("Service", reg_str(id.service)),
                m(MARKER, reg_str(&r.port.identity)),
            ],
        );
        block(
            &format!("{inst}\\Device Parameters"),
            &[m("PortName", reg_str(&com))],
        );
        let mangled = id.instance.replace('\\', "#");
        let iface = format!("{CLASSES_ROOT}{IFACE_COMPORT}\\##?#{mangled}#{IFACE_COMPORT}");
        block(
            &iface,
            &[
                m("DeviceInstance", reg_str(&id.instance)),
                m(MARKER, reg_str(&r.port.identity)),
            ],
        );
        block(
            &format!("{iface}\\#"),
            &[m(
                "SymbolicLink",
                reg_str(&format!("\\\\?\\{mangled}#{IFACE_COMPORT}")),
            )],
        );
        block(
            &format!("{iface}\\#\\Control"),
            &[m("Linked", "dword:00000001".into())],
        );
    }
    o
}

/// One WMI property value as the bridge reads it (patch 0031): strings `REG_SZ`, integers
/// and booleans `REG_DWORD`.
enum WmiValue {
    Str(String),
    Num(u32),
}

/// The WMI rows of one port: `Win32_SerialPort` (root\cimv2) and `MSSerial_PortName`
/// (root\WMI), as Windows reports a port of that kind. `Win32_PnPEntity` needs no row of
/// its own: wbemprox lists the `Enum` instance, Name/Caption from its FriendlyName.
fn wmi_rows(
    r: &Resolved,
    system_name: Option<&str>,
) -> Vec<(String, Vec<(&'static str, WmiValue)>)> {
    use WmiValue::{Num, Str};
    let id = pnp_identity(r);
    let com = format!("COM{}", r.com);
    let name = format!("{} ({com})", id.desc);
    // COMMPROP dwMaxBaud of Windows' drivers: serial.sys reports 115200, USB ports BAUD_128K.
    let max_baud = if id.service == "Serial" {
        115_200
    } else {
        128_000
    };
    let row = format!("COM{:03}", r.com);
    let mut port = vec![
        ("Availability", Num(2)),
        ("Binary", Num(1)),
        ("Caption", Str(name.clone())),
        ("ConfigManagerErrorCode", Num(0)),
        ("CreationClassName", Str("Win32_SerialPort".into())),
        ("Description", Str(id.desc.into())),
        ("DeviceID", Str(com.clone())),
        ("MaxBaudRate", Num(max_baud)),
        ("MaximumInputBufferSize", Num(0)),
        ("MaximumOutputBufferSize", Num(0)),
        ("Name", Str(name)),
        ("OSAutoDiscovered", Num(1)),
        ("PNPDeviceID", Str(id.instance.clone())),
        ("PowerManagementSupported", Num(0)),
        ("ProviderType", Str("RS232 Serial Port".into())),
        ("SettableBaudRate", Num(1)),
        ("SettableDataBits", Num(1)),
        ("SettableFlowControl", Num(1)),
        ("SettableParity", Num(1)),
        ("SettableParityCheck", Num(1)),
        ("SettableStopBits", Num(1)),
        ("Status", Str("OK".into())),
        ("StatusInfo", Num(3)),
        (
            "SystemCreationClassName",
            Str("Win32_ComputerSystem".into()),
        ),
    ];
    if let Some(s) = system_name {
        port.push(("SystemName", Str(s.into())));
    }
    vec![
        (format!("Win32_SerialPort\\{row}"), port),
        (
            format!("MSSerial_PortName\\{row}"),
            vec![
                ("Active", Num(1)),
                ("InstanceName", Str(format!("{}_0", id.instance))),
                ("PortName", Str(com)),
            ],
        ),
    ]
}

/// The .reg blocks of the ports' WMI rows (`WMI_ROOT`), each marked like the Enum keys.
fn wmi_blocks(ports: &[Resolved], (secs, ft): (u64, u64), system_name: Option<&str>) -> String {
    let mut o = String::new();
    for r in ports {
        for (key, values) in wmi_rows(r, system_name) {
            o.push_str(&format!(
                "\n[{}] {secs}\n#time={ft:x}\n",
                reg_key(&format!("{WMI_ROOT}{key}"))
            ));
            for (n, v) in values {
                let v = match v {
                    WmiValue::Str(s) => reg_str(&s),
                    WmiValue::Num(n) => format!("dword:{n:08x}"),
                };
                o.push_str(&format!("{}={v}\n", reg_str(n)));
            }
            o.push_str(&format!(
                "{}={}\n",
                reg_str(MARKER),
                reg_str(&r.port.identity)
            ));
        }
    }
    o
}

/// The computer name Wine stored in the environment's registry (`Win32_SerialPort.SystemName`),
/// when it is a plain .reg string.
fn computer_name(text: &str) -> Option<String> {
    let header = format!("[{}]", reg_key(COMPUTER_NAME_KEY)).to_ascii_lowercase();
    let (_, b) = blocks(text).into_iter().find(|(_, b)| {
        b.lines()
            .next()
            .is_some_and(|l| l.to_ascii_lowercase().starts_with(&header))
    })?;
    let v = b
        .lines()
        .find_map(|l| l.strip_prefix("\"ComputerName\"=\""))?
        .strip_suffix('"')?;
    (!v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_graphic() && c != '\\' && c != '"'))
    .then(|| v.to_string())
}

/// Split .reg text into (header path as written, block text incl. its trailing blank line).
/// Text before the first key (the file header) has path None.
fn blocks(text: &str) -> Vec<(Option<&str>, &str)> {
    let mut out: Vec<(Option<&str>, &str)> = Vec::new();
    let mut start = 0;
    let mut cur: Option<&str> = None;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with('[') {
            if pos > start || cur.is_some() {
                out.push((cur, &text[start..pos]));
            }
            start = pos;
            cur = line
                .find("] ")
                .or_else(|| line.rfind(']'))
                .map(|e| &line[1..e]);
        }
        pos += line.len();
    }
    if pos > start || cur.is_some() {
        out.push((cur, &text[start..pos]));
    }
    out
}

/// Remove the keys this module wrote (blocks carrying the marker and their subkeys).
fn remove_marked(text: &str) -> String {
    let bl = blocks(text);
    let marker = format!("\"{MARKER}\"=");
    let owned: Vec<String> = bl
        .iter()
        .filter(|(k, b)| {
            k.is_some_and(|k| {
                k.starts_with(&reg_key(ENUM_ROOT))
                    || k.starts_with(&reg_key(CLASSES_ROOT))
                    || k.starts_with(&reg_key(WMI_ROOT))
            }) && b.lines().any(|l| l.starts_with(&marker))
        })
        .filter_map(|(k, _)| k.map(|k| k.to_ascii_lowercase()))
        .collect();
    if owned.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for (k, b) in bl {
        let gone = k.is_some_and(|k| {
            let k = k.to_ascii_lowercase();
            owned
                .iter()
                .any(|o| k == *o || k.starts_with(&format!("{o}\\\\")))
        });
        if !gone {
            out.push_str(b);
        }
    }
    // Blocks keep the blank line before the next key: the new last one ends like Wine's.
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

/// Set the `"COMn"` values of `[Software\\Wine\\Ports]` to exactly `ports` (other values,
/// e.g. LPT, stay). The key gets a new write time when it changes.
fn set_ports(text: &str, ports: &[Resolved], (secs, ft): (u64, u64)) -> String {
    let want: Vec<String> = ports
        .iter()
        .filter(|r| device_path_allowed(&r.path))
        .map(|r| format!("\"COM{}\"={}\n", r.com, reg_str(&r.path)))
        .collect();
    let header = format!("[{}]", reg_key(PORTS_KEY)).to_ascii_lowercase();
    let is_com_value = |l: &str| {
        l.strip_prefix('"')
            .and_then(|r| r.split_once("\"="))
            .and_then(|(n, _)| com_link_number(n))
            .is_some()
    };
    let bl = blocks(text);
    let mut out = String::with_capacity(text.len() + 256);
    let mut found = false;
    for (k, b) in bl {
        let is_ports = k.is_some()
            && b.lines().next().is_some_and(|l| {
                l.to_ascii_lowercase().starts_with(&header) && {
                    let rest = &l[header.len()..];
                    rest.is_empty() || rest.starts_with(' ')
                }
            });
        if !is_ports {
            out.push_str(b);
            continue;
        }
        found = true;
        let have: Vec<&str> = b
            .split_inclusive('\n')
            .filter(|l| is_com_value(l))
            .collect();
        let mut sorted_have: Vec<String> = have.iter().map(|s| s.to_string()).collect();
        sorted_have.sort();
        let mut sorted_want = want.clone();
        sorted_want.sort();
        if sorted_have == sorted_want {
            out.push_str(b);
            continue;
        }
        let mut lines: Vec<String> = Vec::new();
        let mut trailing = String::new();
        for (i, l) in b.split_inclusive('\n').enumerate() {
            if i == 0 {
                lines.push(format!("[{}] {secs}\n", reg_key(PORTS_KEY)));
            } else if l.starts_with("#time=") {
                lines.push(format!("#time={ft:x}\n"));
            } else if l.trim_end().is_empty() {
                trailing.push_str(l);
            } else if !is_com_value(l) {
                lines.push(l.to_string());
            }
        }
        lines.extend(want.iter().cloned());
        out.push_str(&lines.concat());
        out.push_str(&trailing);
    }
    if !found && !want.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!(
            "\n[{}] {secs}\n#time={ft:x}\n{}",
            reg_key(PORTS_KEY),
            want.concat()
        ));
    }
    out
}

/// The registry text of `system.reg` with exactly `ports` published (Ports values, Enum
/// devices, COM port interfaces, WMI rows).
fn registry_text(text: &str, ports: &[Resolved], now: (u64, u64)) -> String {
    let mut t = set_ports(&remove_marked(text), ports, now);
    let add = pnp_blocks(ports, now) + &wmi_blocks(ports, now, computer_name(text).as_deref());
    if !add.is_empty() {
        while t.ends_with("\n\n") {
            t.pop();
        }
        if !t.ends_with('\n') {
            t.push('\n');
        }
        t.push_str(&add);
    }
    t
}

/// Write the ports into a stopped environment's `system.reg` (only when it changes).
/// Returns whether it changed.
pub fn apply_registry(env_dir: &Path, ports: &[Resolved]) -> Result<bool> {
    let path = env_dir.join("system.reg");
    let Some(text) = crate::services::read_reg(&path)? else {
        return Ok(false);
    };
    let new = registry_text(&text, ports, times());
    if new == text {
        return Ok(false);
    }
    crate::services::write_reg(&path, &new)?;
    Ok(true)
}

/// The ports as the environment's record lists them, with presence.
pub fn ports_json(ports: &[SerialPort], resolved: &[Resolved]) -> Value {
    Value::Array(
        ports
            .iter()
            .map(|p| {
                let now = resolved.iter().find(|r| r.port.identity == p.identity);
                json!({
                    "com": format!("COM{}", p.com),
                    "identity": p.identity,
                    "attached": p.in_use(),
                    "present": now.is_some(),
                    "path": now.map(|r| r.path.clone()).unwrap_or_else(|| p.path.clone()),
                    "kind": p.kind,
                    "product": p.product,
                })
            })
            .collect(),
    )
}

/// Add the serial summary to a launch/run result (only for environments with ports).
pub fn with_serial(mut v: Value, serial: Value) -> Value {
    if !serial.is_null() {
        v["serial"] = serial;
    }
    v
}

fn device_json(d: &HostDevice, ports: &[SerialPort]) -> Value {
    let hex = |v: Option<u16>| v.map(|v| format!("{v:04x}"));
    let p = ports.iter().find(|p| p.identity == d.identity);
    json!({
        "path": d.path,
        "dialin": d.dialin,
        "kind": d.kind,
        "identity": d.identity,
        "name": d.name,
        "vendor_id": hex(d.vendor_id),
        "product_id": hex(d.product_id),
        "serial_number": d.serial_number,
        "vendor": d.vendor,
        "product": d.product,
        "interface": d.interface,
        "location_id": d.location_id.map(|l| format!("{l:08x}")),
        "driver": d.driver,
        "com": p.map(|p| format!("COM{}", p.com)),
        "attached": p.is_some_and(SerialPort::in_use),
    })
}

const AGENT_REFUSED: &str =
    "VMMate 1.0 doesn't let AI agents use serial devices; the person can connect it";

/// Serial tools on the runtime (MCP `serial_list`, `serial_attach`, `serial_detach`).
impl crate::runtime::Runtime {
    fn save_meta(&self, meta: &crate::runtime::EnvMeta) -> Result<()> {
        let bytes =
            serde_json::to_vec_pretty(meta).map_err(|e| Error::io("serialize env", e.into()))?;
        crate::policy::write_durable(&self.meta_path(&meta.id), &bytes)
    }

    /// The environment record of `env_dir`, if it is an environment's directory.
    pub(crate) fn meta_of_dir(&self, env_dir: &Path) -> Option<crate::runtime::EnvMeta> {
        let id = env_dir.file_name()?.to_str()?;
        let m = self.meta(id).ok()?;
        (crate::policy::real_path(&m.dir) == crate::policy::real_path(env_dir)).then_some(m)
    }

    /// The attached ports this controller may give an environment now: none when it serves an
    /// agent.
    fn serial_resolve(&self, ports: &mut [SerialPort], devices: &[HostDevice]) -> Vec<Resolved> {
        if self.serves_agent() {
            return vec![];
        }
        resolve(ports, devices)
    }

    /// Device nodes for the sandbox profile of a process in `env_dir`: the attached ports
    /// present now. Empty for an agent's controller and for anything else (no IORegistry walk
    /// without attached ports).
    pub(crate) fn serial_nodes(&self, env_dir: &Path) -> Vec<PathBuf> {
        let Some(mut m) = self.meta_of_dir(env_dir) else {
            return vec![];
        };
        if self.serves_agent() || !m.serial.iter().any(SerialPort::in_use) {
            return vec![];
        }
        self.serial_resolve(&mut m.serial, &host_devices())
            .into_iter()
            .filter(|r| device_path_allowed(&r.path))
            .map(|r| PathBuf::from(r.path))
            .collect()
    }

    /// dosdevices links for the attached ports present now (after link hygiene).
    pub(crate) fn serial_links(&self, meta: &crate::runtime::EnvMeta) -> Result<Value> {
        if meta.serial.is_empty() {
            return Ok(Value::Null);
        }
        let mut ports = meta.serial.clone();
        let resolved = self.serial_resolve(&mut ports, &host_devices());
        let links = apply_links(&meta.dir, &resolved)?;
        Ok(json!({"ports": ports_json(&ports, &resolved), "links": links}))
    }

    /// Write the attached ports into the registry when the environment's wineserver is
    /// down (the next session boots from it); a running session keeps what it loaded.
    pub(crate) fn serial_registry(
        &self,
        meta: &crate::runtime::EnvMeta,
        mut summary: Value,
    ) -> Result<Value> {
        if meta.serial.is_empty() {
            return Ok(summary);
        }
        let state = if crate::env::prefix_is_running(&meta.dir) {
            "deferred: the environment's session is running"
        } else {
            let mut ports = meta.serial.clone();
            let resolved = self.serial_resolve(&mut ports, &host_devices());
            if apply_registry(&meta.dir, &resolved)? {
                "written"
            } else {
                "unchanged"
            }
        };
        summary["registry"] = json!(state);
        Ok(summary)
    }

    /// Apply the record's ports to a stopped environment (links + registry).
    fn serial_apply_stopped(
        &self,
        meta: &crate::runtime::EnvMeta,
        devices: &[HostDevice],
    ) -> Result<Value> {
        let mut ports = meta.serial.clone();
        let resolved = self.serial_resolve(&mut ports, devices);
        let links = apply_links(&meta.dir, &resolved)?;
        let written = apply_registry(&meta.dir, &resolved)?;
        Ok(
            json!({"links": links, "registry_written": written, "ports": ports_json(&ports, &resolved)}),
        )
    }

    /// After `env_reset` re-cloned the environment: same ports, same numbers.
    pub(crate) fn serial_restore(&self, id: &str, ports: &[SerialPort]) -> Result<()> {
        if ports.is_empty() {
            return Ok(());
        }
        let meta = crate::runtime::with_env_net_lock(self.home(), id, || {
            let mut meta = self.meta(id)?;
            meta.serial = ports.to_vec();
            self.save_meta(&meta)?;
            Ok(meta)
        })?;
        self.serial_apply_stopped(&meta, &host_devices())?;
        Ok(())
    }

    /// The Mac's serial devices (IORegistry, nothing opened) and, with `env`, the COM
    /// number each has there plus the environment's reserved ports.
    pub fn serial_list(&self, env: Option<&str>) -> Result<Value> {
        let devices = host_devices();
        let ports = match env {
            Some(id) => self.meta(id)?.serial,
            None => vec![],
        };
        let mut ports_now = ports.clone();
        let resolved = resolve(&mut ports_now, &devices);
        let mut v = json!({
            "devices": devices.iter().map(|d| device_json(d, &ports)).collect::<Vec<_>>(),
            "note": "Listing reads the IORegistry only; no device is opened. A device reaches an environment only through serial_attach.",
        });
        if let Some(id) = env {
            v["env"] = json!(id);
            v["ports"] = ports_json(&ports_now, &resolved);
        }
        Ok(v)
    }

    /// Attach one device (a `/dev/cu.*` node or its identity from `serial_list`) as COMn: the
    /// next session sees it in dosdevices, the registry and SetupAPI, and its processes may
    /// open exactly that node. A lingering session is stopped first; refused while an app runs,
    /// and refused to an agent before anything is looked up.
    pub fn serial_attach(&self, id: &str, device: &str, com: Option<u16>) -> Result<Value> {
        if self.serves_agent() {
            return Err(Error::PolicyViolation(AGENT_REFUSED.into()));
        }
        let meta = self.meta(id)?;
        self.lock_env(id)?;
        if let Some(e) = self.busy_with_live_app(id) {
            return Err(e);
        }
        let devices = host_devices();
        let d = find_device(&devices, device).ok_or_else(|| {
            Error::NotFound(format!(
                "serial device {device:?} (serial_list shows this Mac's devices: {})",
                devices
                    .iter()
                    .map(|d| d.path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;
        let mut preview = meta.serial.clone();
        attach(&mut preview, &d, com)?;
        self.stop_env(id, &meta.dir)?;
        let (n, meta) = crate::runtime::with_env_net_lock(self.home(), id, || {
            let mut m = self.meta(id)?;
            let n = attach(&mut m.serial, &d, com)?;
            self.save_meta(&m)?;
            Ok((n, m))
        })?;
        let applied = self.serial_apply_stopped(&meta, &devices)?;
        Ok(
            json!({"env": id, "com": format!("COM{n}"), "device": device_json(&d, &meta.serial), "applied": applied}),
        )
    }

    /// Detach a device (identity, node or `COMn`): its link, registry entries and sandbox
    /// access go; its COM number stays reserved for it. Refused while an app runs.
    pub fn serial_detach(&self, id: &str, device: &str) -> Result<Value> {
        let meta = self.meta(id)?;
        self.lock_env(id)?;
        if let Some(e) = self.busy_with_live_app(id) {
            return Err(e);
        }
        let mut preview = meta.serial.clone();
        detach(&mut preview, device)?;
        self.stop_env(id, &meta.dir)?;
        let (p, meta) = crate::runtime::with_env_net_lock(self.home(), id, || {
            let mut m = self.meta(id)?;
            let p = detach(&mut m.serial, device)?;
            self.save_meta(&m)?;
            Ok((p, m))
        })?;
        let applied = self.serial_apply_stopped(&meta, &host_devices())?;
        Ok(
            json!({"env": id, "detached": format!("COM{}", p.com), "identity": p.identity, "applied": applied}),
        )
    }
}

/// MCP tool definitions (registered by mcp.rs in one block).
pub fn mcp_tools(env: &Value) -> Vec<Value> {
    let t = |name: &str, desc: &str, props: Value, req: &[&str]| json!({"name": name, "description": desc, "inputSchema": {"type": "object", "properties": props, "required": req, "additionalProperties": false}});
    let s = |d: &str| json!({"type": "string", "description": d});
    vec![
        t(
            "serial_list",
            "List this Mac's serial devices (USB-serial adapters such as FTDI/CP210x/CH340/CDC-ACM, Bluetooth ports) from the IORegistry without opening any of them: node (/dev/cu.*), vendor/product id, serial number, names, driver. With env: the COM number each device has in that environment and whether it is attached.",
            json!({"env": env}),
            &[],
        ),
        t(
            "serial_attach",
            "VMMate 1.0 doesn't let AI agents use serial devices: this call is refused to an agent; the person can connect the device. Attaches one serial device to an environment as COMn (explicit opt-in per device; environments have none by default). Windows apps then find it like on Windows (CreateFile \\\\.\\COMn, HKLM\\HARDWARE\\DEVICEMAP\\SERIALCOMM, QueryDosDevice, SetupAPI Ports class) and the sandbox lets the environment open exactly that node. The COM number is stable per device (vendor/product/serial number), from COM3 up unless `com` is given. The environment must not be running an app; a lingering session is stopped. VMMate itself never writes to the device: the app does, under the user's control.",
            json!({"env": env, "device": s("Node (/dev/cu.*) or identity from serial_list"), "com": json!({"type": "integer", "description": "COM number to use (1-255); default: the device's number in this environment, else the lowest free from 3"})}),
            &["env", "device"],
        ),
        t(
            "serial_detach",
            "Detach a serial device from an environment (by node, identity or COMn): its COMn link, registry entries and sandbox access go; the number stays reserved for that device. The environment must not be running an app.",
            json!({"env": env, "device": s("Node, identity or COMn")}),
            &["env", "device"],
        ),
    ]
}

/// MCP/CLI dispatch of the serial tools; None for any other tool name.
pub fn mcp_dispatch(rt: &crate::runtime::Runtime, name: &str, a: &Value) -> Option<Result<Value>> {
    let str_arg = |k: &str| {
        a.get(k)
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidArgument(format!("missing string argument {k:?}")))
    };
    Some(match name {
        "serial_list" => rt.serial_list(a.get("env").and_then(Value::as_str)),
        "serial_attach" => (|| {
            let com = match a.get("com").and_then(Value::as_u64) {
                Some(n) => Some(u16::try_from(n).map_err(|_| {
                    Error::InvalidArgument(format!("com must be 1..={MAX_COM}, got {n}"))
                })?),
                None => None,
            };
            rt.serial_attach(str_arg("env")?, str_arg("device")?, com)
        })(),
        "serial_detach" => (|| rt.serial_detach(str_arg("env")?, str_arg("device")?))(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb(path: &str, vid: u16, pid: u16, sn: Option<&str>, iface: Option<u8>) -> HostDevice {
        let mut d = HostDevice {
            path: path.into(),
            dialin: Some(path.replace("/dev/cu.", "/dev/tty.")),
            kind: "usb",
            identity: String::new(),
            name: path.trim_start_matches("/dev/cu.").into(),
            vendor_id: Some(vid),
            product_id: Some(pid),
            serial_number: sn.map(str::to_string),
            vendor: Some("FTDI".into()),
            product: Some("USB Serial Interface".into()),
            interface: iface,
            location_id: Some(0x0110_0000),
            driver: Some("AppleUSBFTDI".into()),
        };
        d.identity = identity(&d);
        d
    }

    #[test]
    fn device_paths_are_callout_nodes_or_pty_slaves_only() {
        for ok in [
            "/dev/cu.usbserial-A10KXYZA",
            "/dev/cu.usbmodem14101",
            "/dev/cu.Bluetooth-Incoming-Port",
            "/dev/ttys004",
            "/dev/ttys1000",
        ] {
            assert!(device_path_allowed(ok), "{ok}");
        }
        for bad in [
            "/dev/rdisk0",
            "/dev/disk0s1",
            "/dev/tty.usbserial-A1",
            "/dev/tty",
            "/dev/ttys",
            "/dev/ttysx",
            "/dev/cu.",
            "/dev/cu..",
            "/dev/cu.a/../rdisk0",
            "/dev/cu.a b",
            "/dev/cu.a\"",
            "/dev/null",
            "/Users/x/cu.a",
            "dev/cu.a",
            "/dev/fd/3",
        ] {
            assert!(!device_path_allowed(bad), "{bad}");
        }
    }

    #[test]
    fn identity_prefers_serial_then_location_and_keeps_the_interface() {
        let a = usb(
            "/dev/cu.usbserial-A1",
            0x0403,
            0x6001,
            Some("A10KXYZ"),
            Some(0),
        );
        assert_eq!(a.identity, "usb:0403:6001:sn=A10KXYZ:if=0");
        let mut b = usb("/dev/cu.usbmodem1", 0x2341, 0x0043, None, None);
        assert_eq!(b.identity, "usb:2341:0043:loc=01100000");
        b.location_id = None;
        assert_eq!(identity(&b), "usb:2341:0043:node=/dev/cu.usbmodem1");
        let bt = HostDevice {
            vendor_id: None,
            product_id: None,
            kind: "bluetooth",
            ..usb("/dev/cu.Bluetooth-Incoming-Port", 0, 0, None, None)
        };
        assert_eq!(identity(&bt), "dev:/dev/cu.Bluetooth-Incoming-Port");
    }

    #[test]
    fn com_numbers_are_stable_per_identity_and_start_at_com3() {
        let a = usb("/dev/cu.usbserial-A", 0x0403, 0x6001, Some("A"), Some(0));
        let b = usb("/dev/cu.usbserial-B", 0x0403, 0x6001, Some("B"), Some(0));
        let c = usb("/dev/cu.usbserial-C", 0x0403, 0x6001, Some("C"), Some(0));
        let mut ports = vec![];
        assert_eq!(attach(&mut ports, &a, None).unwrap(), 3);
        assert_eq!(attach(&mut ports, &b, None).unwrap(), 4);
        // Detached: the number stays reserved for it.
        detach(&mut ports, "COM3").unwrap();
        assert_eq!(attach(&mut ports, &c, None).unwrap(), 5);
        // Same device again (even at another node): same number.
        let mut a2 = a.clone();
        a2.path = "/dev/cu.usbserial-A-moved".into();
        assert_eq!(attach(&mut ports, &a2, None).unwrap(), 3);
        assert_eq!(ports.iter().find(|p| p.com == 3).unwrap().path, a2.path);
        // A requested number held by an attached device is refused...
        assert!(matches!(
            attach(&mut ports, &c, Some(4)),
            Err(Error::Busy(_))
        ));
        // ...one held by a detached device is taken over.
        detach(&mut ports, &b.identity).unwrap();
        assert_eq!(attach(&mut ports, &c, Some(4)).unwrap(), 4);
        assert!(ports.iter().all(|p| p.identity != b.identity));
        assert_eq!(attach(&mut ports, &b, None).unwrap(), 5);
        assert!(matches!(
            attach(&mut ports, &b, Some(0)),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            attach(&mut ports, &b, Some(256)),
            Err(Error::InvalidArgument(_))
        ));
        assert!(detach(&mut ports, "COM99").is_err());
    }

    #[test]
    fn resolve_follows_the_identity_to_the_node_and_skips_absent_devices() {
        let a = usb("/dev/cu.usbserial-A", 0x0403, 0x6001, Some("A"), Some(0));
        let b = usb("/dev/cu.usbserial-B", 0x0403, 0x6001, Some("B"), Some(0));
        let mut ports = vec![];
        attach(&mut ports, &a, None).unwrap();
        attach(&mut ports, &b, None).unwrap();
        detach(&mut ports, "COM4").unwrap();
        let mut moved = a.clone();
        moved.path = "/dev/cu.usbserial-A2".into();
        let r = resolve(&mut ports, &[moved.clone(), b.clone()]);
        assert_eq!(r.len(), 1, "B is detached");
        assert_eq!((r[0].com, r[0].path.as_str()), (3, "/dev/cu.usbserial-A2"));
        assert!(resolve(&mut ports, &[b]).is_empty(), "A unplugged");
    }

    /// A record saved without the person's mark is not given to the environment and does not hold
    /// its number; the person attaching the device again marks it.
    #[test]
    fn a_saved_port_without_the_persons_mark_is_not_used() {
        let a = usb("/dev/cu.usbserial-A", 0x0403, 0x6001, Some("A"), Some(0));
        let b = usb("/dev/cu.usbserial-B", 0x0403, 0x6001, Some("B"), Some(0));
        let mut ports = vec![];
        attach(&mut ports, &a, None).unwrap();
        let mut saved = serde_json::to_value(&ports).unwrap();
        assert_eq!(saved[0]["by_person"], true);
        saved[0].as_object_mut().unwrap().remove("by_person");
        let mut old: Vec<SerialPort> = serde_json::from_value(saved).unwrap();
        assert!(old[0].attached && !old[0].by_person);
        let devices = [a.clone(), b.clone()];
        assert!(resolve(&mut old, &devices).is_empty());
        assert_eq!(ports_json(&old, &[])[0]["attached"], false);
        assert_eq!(device_json(&a, &old)["attached"], false);
        let mut taken = old.clone();
        assert_eq!(attach(&mut taken, &b, Some(3)).unwrap(), 3);
        assert_eq!(attach(&mut old, &a, None).unwrap(), 3);
        assert_eq!(resolve(&mut old, &devices).len(), 1);
    }

    fn resolved(com: u16, d: &HostDevice) -> Resolved {
        Resolved {
            com,
            path: d.path.clone(),
            port: SerialPort::from_device(d, com),
        }
    }

    const REG: &str = "WINE REGISTRY Version 2\n;; All keys relative to REGISTRY\\\\Machine\n\n#arch=win64\n\n[Software\\\\Wine\\\\Ports] 1791879821\n#time=1dd5aec27b95b84\n\"LPT1\"=\"/dev/lp0\"\n\n[Software\\\\Wow6432Node\\\\Wine\\\\Ports] 1791879821\n#link\n\n[System\\\\ControlSet001\\\\Enum\\\\HID\\\\VID_845E&PID_0001\\\\0] 1791980573\n\"Class\"=\"HIDClass\"\n";

    #[test]
    fn registry_publishes_ports_and_pnp_keys_and_removes_them_again() {
        let a = usb(
            "/dev/cu.usbserial-A10KXYZA",
            0x0403,
            0x6001,
            Some("A10KXYZ"),
            Some(0),
        );
        let pty = pty_like("/dev/ttys012");
        let ports = [resolved(3, &a), resolved(7, &pty)];
        let t = registry_text(REG, &ports, (100, 0xabc));
        assert!(t.contains(
            "[Software\\\\Wine\\\\Ports] 100\n#time=abc\n\"LPT1\"=\"/dev/lp0\"\n\"COM3\"=\"/dev/cu.usbserial-A10KXYZA\"\n\"COM7\"=\"/dev/ttys012\"\n\n"
        ), "{t}");
        assert!(t.contains("[System\\\\ControlSet001\\\\Enum\\\\FTDIBUS\\\\VID_0403+PID_6001+A10KXYZA\\\\0000] 100\n"), "{t}");
        assert!(t.contains("\"FriendlyName\"=\"USB Serial Port (COM3)\"\n"));
        assert!(t.contains("\"HardwareID\"=str(7):\"FTDIBUS\\\\COMPORT&VID_0403&PID_6001\\0FTDIBUS\\\\COMPORT\\0\"\n"), "{t}");
        assert!(t.contains("[System\\\\ControlSet001\\\\Enum\\\\FTDIBUS\\\\VID_0403+PID_6001+A10KXYZA\\\\0000\\\\Device Parameters] 100\n#time=abc\n\"PortName\"=\"COM3\"\n"));
        assert!(t.contains("[System\\\\ControlSet001\\\\Enum\\\\ROOT\\\\PORTS\\\\0007] 100\n"));
        assert!(t.contains("\"FriendlyName\"=\"Communications Port (COM7)\"\n"));
        assert!(t.contains("[System\\\\ControlSet001\\\\Control\\\\DeviceClasses\\\\{86e0d1e0-8089-11d0-9ce4-08a0c9e7ae4e}\\\\##?#FTDIBUS#VID_0403+PID_6001+A10KXYZA#0000#{86e0d1e0-8089-11d0-9ce4-08a0c9e7ae4e}\\\\#\\\\Control] 100\n#time=abc\n\"Linked\"=dword:00000001\n"), "{t}");
        assert!(t.contains("\"SymbolicLink\"=\"\\\\\\\\?\\\\FTDIBUS#VID_0403+PID_6001+A10KXYZA#0000#{86e0d1e0-8089-11d0-9ce4-08a0c9e7ae4e}\"\n"), "{t}");
        assert!(t.contains("[Software\\\\Wine\\\\Vmmate\\\\Wmi\\\\Win32_SerialPort\\\\COM003] 100\n#time=abc\n\"Availability\"=dword:00000002\n"), "{t}");
        assert!(t.contains("\"Name\"=\"USB Serial Port (COM3)\"\n\"OSAutoDiscovered\"=dword:00000001\n\"PNPDeviceID\"=\"FTDIBUS\\\\VID_0403+PID_6001+A10KXYZA\\\\0000\"\n"), "{t}");
        assert!(t.contains("[Software\\\\Wine\\\\Vmmate\\\\Wmi\\\\MSSerial_PortName\\\\COM007] 100\n#time=abc\n\"Active\"=dword:00000001\n\"InstanceName\"=\"ROOT\\\\PORTS\\\\0007_0\"\n\"PortName\"=\"COM7\"\n\"VmmateSerial\"=\"pty:/dev/ttys012\"\n"), "{t}");
        assert!(
            !t.contains("SystemName"),
            "no computer name in this registry: {t}"
        );
        assert!(
            t.contains("[System\\\\ControlSet001\\\\Enum\\\\HID\\\\VID_845E&PID_0001\\\\0]"),
            "other keys stay"
        );
        // Idempotent: same ports, same text (apart from nothing: the times are equal here).
        assert_eq!(registry_text(&t, &ports, (100, 0xabc)), t);
        // Detach one: its keys and value go, the other stays.
        let t2 = registry_text(&t, &ports[1..], (200, 0xdef));
        assert!(!t2.contains("FTDIBUS") && !t2.contains("COM003"), "{t2}");
        assert!(t2.contains("Win32_SerialPort\\\\COM007]"), "{t2}");
        assert!(!t2.contains("\"COM3\""));
        assert!(t2.contains("\"COM7\"=\"/dev/ttys012\""));
        // Nothing attached: back to the original text except the Ports key's write time.
        let t3 = registry_text(&t2, &[], (300, 0x123));
        assert!(
            !t3.contains("COM7") && !t3.contains(MARKER) && !t3.contains("Wmi"),
            "{t3}"
        );
        assert_eq!(
            t3.replace(
                "[Software\\\\Wine\\\\Ports] 300\n#time=123\n",
                "[Software\\\\Wine\\\\Ports] 1791879821\n#time=1dd5aec27b95b84\n"
            ),
            REG
        );
        // Unchanged when nothing changes.
        assert_eq!(registry_text(REG, &[], (1, 1)), REG);
    }

    #[test]
    fn registry_adds_the_ports_key_when_missing_and_escapes_strings() {
        let base = "WINE REGISTRY Version 2\n\n[A] 1\n\"x\"=\"y\"\n";
        let mut d = usb(
            "/dev/cu.usbmodem1",
            0x2341,
            0x0043,
            Some("85\"3\\x"),
            Some(2),
        );
        d.vendor = Some("Ar\"duino\\".into());
        let t = registry_text(base, &[resolved(9, &d)], (5, 6));
        assert!(t.starts_with(base), "{t}");
        assert!(
            t.contains(
                "\n[Software\\\\Wine\\\\Ports] 5\n#time=6\n\"COM9\"=\"/dev/cu.usbmodem1\"\n"
            ),
            "{t}"
        );
        assert!(
            t.contains("Enum\\\\USB\\\\VID_2341&PID_0043&MI_02\\\\853x]"),
            "{t}"
        );
        assert!(t.contains("\"Mfg\"=\"Ar\\\"duino\\\\\"\n"), "{t}");
        let back = registry_text(&t, &[], (7, 8));
        assert!(!back.contains("Enum") && !back.contains("COM9"), "{back}");
    }

    #[test]
    fn wmi_rows_name_the_port_like_windows_and_carry_the_computer_name() {
        let reg = format!(
            "{REG}\n[System\\\\ControlSet001\\\\Control\\\\ComputerName\\\\ComputerName] 1\n#time=1\n\"ComputerName\"=\"MAC-1\"\n"
        );
        assert_eq!(computer_name(&reg).as_deref(), Some("MAC-1"));
        assert_eq!(computer_name(REG), None);
        let odd = reg.replace("MAC-1", "A\\\\B");
        assert_eq!(computer_name(&odd), None, "escaped names are left out");
        let cdc = usb("/dev/cu.usbmodem1", 0x2341, 0x0043, Some("853"), None);
        let t = registry_text(
            &reg,
            &[resolved(12, &cdc), resolved(4, &pty_like("/dev/ttys3"))],
            (9, 9),
        );
        assert!(
            t.contains("[Software\\\\Wine\\\\Vmmate\\\\Wmi\\\\Win32_SerialPort\\\\COM012] 9\n"),
            "{t}"
        );
        assert!(
            t.contains("\"Caption\"=\"USB Serial Device (COM12)\"\n"),
            "{t}"
        );
        assert!(
            t.contains("\"MaxBaudRate\"=dword:0001f400\n"),
            "USB: 128000 {t}"
        );
        assert!(
            t.contains("\"MaxBaudRate\"=dword:0001c200\n"),
            "serial.sys: 115200 {t}"
        );
        assert!(t.contains("\"SystemName\"=\"MAC-1\"\n"), "{t}");
        assert!(
            t.contains("\"InstanceName\"=\"USB\\\\VID_2341&PID_0043\\\\853_0\"\n"),
            "{t}"
        );
        // Rows sort by COM number (wineserver lists subkeys by name).
        let (a, b) = (
            t.find("Win32_SerialPort\\\\COM004]"),
            t.find("Win32_SerialPort\\\\COM012]"),
        );
        assert!(a.is_some() && b.is_some());
        assert_eq!(
            registry_text(&registry_text(&t, &[], (10, 10)), &[], (10, 10))
                .matches("Wmi")
                .count(),
            0
        );
    }

    #[test]
    fn com_link_names() {
        assert_eq!(com_link_number("com3"), Some(3));
        assert_eq!(com_link_number("COM255"), Some(255));
        assert_eq!(com_link_number("com"), None);
        assert_eq!(com_link_number("com1x"), None);
        assert_eq!(com_link_number("com1234"), None);
        assert_eq!(com_link_number("c:"), None);
    }

    fn pty_like(path: &str) -> HostDevice {
        HostDevice {
            path: path.into(),
            dialin: None,
            kind: "pty",
            identity: format!("pty:{path}"),
            name: path.into(),
            vendor_id: None,
            product_id: None,
            serial_number: None,
            vendor: None,
            product: None,
            interface: None,
            location_id: None,
            driver: None,
        }
    }

    #[test]
    fn links_are_exactly_the_resolved_ports() {
        let root = crate::policy::real_path(&std::env::temp_dir())
            .join(format!("vmm-serial-links-{}", std::process::id()));
        let dd = root.join("dosdevices");
        std::fs::create_dir_all(&dd).unwrap();
        std::os::unix::fs::symlink("../drive_c", dd.join("c:")).unwrap();
        std::os::unix::fs::symlink("/dev/cu.old", dd.join("com3")).unwrap();
        std::os::unix::fs::symlink("/dev/rdisk0", dd.join("COM9")).unwrap();
        std::fs::write(dd.join("com5"), b"x").unwrap();
        let p = pty_like("/dev/ttys012");
        let made = apply_links(&root, &[resolved(3, &p)]).unwrap();
        assert_eq!(made, vec!["com3 -> /dev/ttys012".to_string()]);
        let mut names: Vec<String> = std::fs::read_dir(&dd)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["c:", "com3"]);
        assert_eq!(
            std::fs::read_link(dd.join("com3")).unwrap(),
            PathBuf::from("/dev/ttys012")
        );
        apply_links(&root, &[]).unwrap();
        assert!(std::fs::symlink_metadata(dd.join("com3")).is_err());
        assert!(std::fs::symlink_metadata(dd.join("c:")).is_ok());
        // a guest-made comN directory with content is removed, a link in it never followed
        let outside_keep = root.with_extension("keep");
        std::fs::create_dir_all(&outside_keep).unwrap();
        std::fs::write(outside_keep.join("precious"), b"y").unwrap();
        std::fs::create_dir_all(dd.join("COM4/sub")).unwrap();
        std::os::unix::fs::symlink(&outside_keep, dd.join("COM4/sub/out")).unwrap();
        apply_links(&root, &[]).unwrap();
        assert!(std::fs::symlink_metadata(dd.join("COM4")).is_err());
        assert!(outside_keep.join("precious").is_file());
        std::fs::remove_dir_all(&outside_keep).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_dosdevices_swapped_for_a_link_changes_nothing_outside() {
        // a joined run's serial links on an environment whose guest swapped dosdevices for a link
        // to a user directory holding comN entries: refused, the directory untouched
        let root = crate::policy::real_path(&std::env::temp_dir())
            .join(format!("vmm-serial-swap-{}", std::process::id()));
        let user = root.with_extension("user");
        std::fs::create_dir_all(root.join("drive_c")).unwrap();
        std::fs::create_dir_all(user.join("com7")).unwrap();
        std::fs::write(user.join("com7/data"), b"keep").unwrap();
        std::fs::write(user.join("COM8"), b"keep").unwrap();
        std::os::unix::fs::symlink(&user, root.join("dosdevices")).unwrap();
        let before = listing(&user);
        let p = pty_like("/dev/ttys012");
        let r = apply_links(&root, &[resolved(3, &p)]);
        assert!(matches!(r, Err(Error::PolicyViolation(_))), "{r:?}");
        assert_eq!(listing(&user), before);
        assert!(std::fs::symlink_metadata(user.join("com3")).is_err());
        // a file in place of dosdevices: refused the same way
        std::fs::remove_file(root.join("dosdevices")).unwrap();
        std::fs::write(root.join("dosdevices"), b"x").unwrap();
        assert!(matches!(
            apply_links(&root, &[]),
            Err(Error::PolicyViolation(_))
        ));
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&user).unwrap();
    }

    #[test]
    fn a_listing_error_is_not_the_end_of_the_directory() {
        // readdir's null means the end only with errno 0: an error mid-listing fails the
        // listing, so a removal never stops early and reports success
        let mut items = vec![
            Ok(Some(b".".to_vec())),
            Ok(Some(b"com3".to_vec())),
            Ok(None),
        ];
        items.reverse();
        let got = at::collect(|| items.pop().unwrap()).unwrap();
        assert_eq!(got, vec![std::ffi::OsString::from("com3")]);
        let mut items = vec![
            Ok(Some(b"com3".to_vec())),
            Err(std::io::Error::from_raw_os_error(libc::EIO)),
            Ok(Some(b"com4".to_vec())),
            Ok(None),
        ];
        items.reverse();
        let e = at::collect(|| items.pop().unwrap()).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EIO));
        // the real listing of a directory still ends cleanly
        let root = crate::policy::real_path(&std::env::temp_dir())
            .join(format!("vmm-serial-list-{}", crate::env::new_id()));
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("b"), b"x").unwrap();
        let fd = at::open_dir(&root).unwrap();
        let mut names = at::list(&fd).unwrap();
        names.sort();
        assert_eq!(names, ["a", "b"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_name_that_is_not_utf8_in_a_com_directory_does_not_block_the_links() {
        use std::os::unix::ffi::OsStrExt;
        let root = crate::policy::real_path(&std::env::temp_dir())
            .join(format!("vmm-serial-utf8-{}", crate::env::new_id()));
        let dd = root.join("dosdevices");
        std::fs::create_dir_all(dd.join("COM4/sub")).unwrap();
        let bad = OsStr::from_bytes(b"x\xffy");
        // a byte name reaches the kernel as is (never refused as not UTF-8): absent, NotFound
        let fd = at::open_dir(&dd).unwrap();
        let e = at::remove(&fd, bad, 0).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e:?}");
        // APFS and HFS+ refuse such names (EILSEQ); where the volume takes one, the comN
        // directory holding it goes like any other
        let made = std::fs::write(dd.join("COM4/sub").join(bad), b"x").is_ok();
        if !made {
            eprintln!("volume refuses names that are not UTF-8: removal part not exercised");
        }
        let p = pty_like("/dev/ttys012");
        let links = apply_links(&root, &[resolved(3, &p)]).unwrap();
        assert_eq!(links, vec!["com3 -> /dev/ttys012".to_string()]);
        assert!(std::fs::symlink_metadata(dd.join("COM4")).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn listing(d: &Path) -> Vec<(String, Vec<u8>)> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            let n = p.strip_prefix(d).unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                for (m, c) in listing(&p) {
                    v.push((format!("{n}/{m}"), c));
                }
            } else {
                v.push((n, std::fs::read(&p).unwrap()));
            }
        }
        v.sort();
        v
    }

    #[test]
    fn a_pty_slave_of_this_user_is_a_device_and_found_by_node() {
        let (mut m, mut s) = (-1, -1);
        // SAFETY: out-pointers valid; the rest may be null.
        let rc = unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0);
        // SAFETY: s is an open tty fd.
        let name = unsafe { CStr::from_ptr(libc::ttyname(s)) }
            .to_string_lossy()
            .into_owned();
        assert!(find_device(&[], &name).is_none(), "refused to everybody");
        assert!(find_device(&[], &format!("pty:{name}")).is_none());
        let _pty = AllowPty::new();
        let d = find_device(&[], &name).expect("pty slave");
        assert_eq!((d.kind, d.identity.clone()), ("pty", format!("pty:{name}")));
        assert!(find_device(&[], "/dev/ttys999999").is_none() || name == "/dev/ttys999999");
        assert!(find_device(&[], "/dev/rdisk0").is_none());
        // SAFETY: closing our own fds.
        unsafe {
            libc::close(s);
            libc::close(m);
        }
    }

    /// Live: the IORegistry listing works on this Mac and every node it reports exists
    /// (listing only; nothing is opened).
    #[test]
    fn host_devices_lists_existing_callout_nodes() {
        for d in host_devices() {
            assert!(device_path_allowed(&d.path), "{d:?}");
            assert!(std::fs::symlink_metadata(&d.path).is_ok(), "{d:?}");
            assert_eq!(identity(&d), d.identity);
        }
    }
}
