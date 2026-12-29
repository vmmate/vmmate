//! Self-test probes for what a confined process can learn about the Mac through Mach services,
//! IOKit and other apps' preferences. Each one only asks whether
//! something is reachable: a bootstrap lookup, a registry property read, a preference key list,
//! an IOKit open that is closed at once. None of them reads the clipboard, starts an FSEvents
//! stream or touches a privacy (TCC) service, so none can raise a prompt.

use std::ffi::{CString, c_char, c_void};

type CFTypeRef = *const c_void;

/// CoreFoundation's callback tables, only ever passed by address.
#[repr(C)]
struct Opaque {
    _p: [u8; 0],
}
type MachPort = u32;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        len: isize,
        enc: u32,
        external: bool,
    ) -> CFTypeRef;
    fn CFPreferencesCopyKeyList(app: CFTypeRef, user: CFTypeRef, host: CFTypeRef) -> CFTypeRef;
    fn CFArrayGetCount(a: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFTypeRef, i: isize) -> CFTypeRef;
    fn CFDictionaryGetCount(d: CFTypeRef) -> isize;
    fn CFDictionaryCreate(
        alloc: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        n: isize,
        kcb: *const Opaque,
        vcb: *const Opaque,
    ) -> CFTypeRef;
    fn CFDataGetLength(d: CFTypeRef) -> isize;
    fn CFDataGetBytePtr(d: CFTypeRef) -> *const u8;
    static kCFTypeDictionaryKeyCallBacks: Opaque;
    static kCFTypeDictionaryValueCallBacks: Opaque;
    fn CFRelease(t: CFTypeRef);
    static kCFPreferencesCurrentUser: CFTypeRef;
    static kCFPreferencesAnyHost: CFTypeRef;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFTypeRef;
    fn IOServiceGetMatchingService(main: MachPort, matching: CFTypeRef) -> MachPort;
    fn IOServiceGetMatchingServices(main: MachPort, matching: CFTypeRef, it: *mut MachPort) -> i32;
    fn IOIteratorNext(it: MachPort) -> MachPort;
    fn IORegistryEntryCreateCFProperty(
        e: MachPort,
        key: CFTypeRef,
        alloc: CFTypeRef,
        opts: u32,
    ) -> CFTypeRef;
    fn IOServiceOpen(service: MachPort, task: MachPort, ty: u32, conn: *mut MachPort) -> i32;
    fn IOServiceClose(conn: MachPort) -> i32;
    fn IOObjectRelease(o: MachPort) -> i32;
    fn IORegistryGetRootEntry(main: MachPort) -> MachPort;
    fn IORegistryEntrySearchCFProperty(
        e: MachPort,
        plane: *const c_char,
        key: CFTypeRef,
        alloc: CFTypeRef,
        opts: u32,
    ) -> CFTypeRef;
    fn IORegistryEntryCreateCFProperties(
        e: MachPort,
        props: *mut CFTypeRef,
        alloc: CFTypeRef,
        opts: u32,
    ) -> i32;
}

unsafe extern "C" {
    static bootstrap_port: MachPort;
    fn bootstrap_look_up(bp: MachPort, name: *const c_char, sp: *mut MachPort) -> i32;
    static mach_task_self_: MachPort;
    fn mach_port_deallocate(task: MachPort, name: MachPort) -> i32;
}

const UTF8: u32 = 0x0800_0100;

fn cfstr(s: &str) -> Option<CFTypeRef> {
    // SAFETY: bytes and length describe `s`; the result is released by the caller.
    let r = unsafe {
        CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, false)
    };
    (!r.is_null()).then_some(r)
}

/// Whether the global Mach service `name` can be looked up.
pub fn mach_lookup(name: &str) -> bool {
    let Ok(n) = CString::new(name) else {
        return false;
    };
    let mut port: MachPort = 0;
    // SAFETY: bootstrap_port is the task's bootstrap port; n is NUL-terminated, port a valid out.
    let kr = unsafe { bootstrap_look_up(bootstrap_port, n.as_ptr(), &mut port) };
    if kr == 0 && port != 0 {
        // SAFETY: a send right we were just given.
        unsafe { mach_port_deallocate(mach_task_self_, port) };
        return true;
    }
    false
}

/// Whether the current user's preferences of `domain` list any key.
pub fn preference_keys(domain: &str) -> bool {
    let Some(d) = cfstr(domain) else {
        return false;
    };
    // SAFETY: d is a valid CFString; the constants are CF's own.
    let keys =
        unsafe { CFPreferencesCopyKeyList(d, kCFPreferencesCurrentUser, kCFPreferencesAnyHost) };
    // SAFETY: d was created above.
    unsafe { CFRelease(d) };
    if keys.is_null() {
        return false;
    }
    // SAFETY: keys is a CFArray we own.
    let n = unsafe { CFArrayGetCount(keys) };
    // SAFETY: released once.
    unsafe { CFRelease(keys) };
    n > 0
}

fn service(class: &str) -> Option<MachPort> {
    let c = CString::new(class).ok()?;
    // SAFETY: c is NUL-terminated; IOServiceGetMatchingService consumes the dictionary.
    let s = unsafe { IOServiceGetMatchingService(0, IOServiceMatching(c.as_ptr())) };
    (s != 0).then_some(s)
}

/// Whether property `prop` of the first IOKit service of `class` is readable.
pub fn iokit_property(class: &str, prop: &str) -> bool {
    let Some(s) = service(class) else {
        return false;
    };
    let Some(k) = cfstr(prop) else {
        // SAFETY: s from IOServiceGetMatchingService.
        unsafe { IOObjectRelease(s) };
        return false;
    };
    // SAFETY: s and k are valid.
    let v = unsafe { IORegistryEntryCreateCFProperty(s, k, std::ptr::null(), 0) };
    // SAFETY: owned objects, released once.
    unsafe {
        CFRelease(k);
        IOObjectRelease(s);
    }
    if v.is_null() {
        return false;
    }
    // SAFETY: v is owned.
    unsafe { CFRelease(v) };
    true
}

/// Whether this Mac has an IOKit service of `class` (nothing is opened).
pub fn iokit_service_exists(class: &str) -> bool {
    match service(class) {
        Some(s) => {
            // SAFETY: s from IOServiceGetMatchingService, released once.
            unsafe { IOObjectRelease(s) };
            true
        }
        None => false,
    }
}

/// Whether a user client of the first IOKit service of `class` can be opened (closed at once).
pub fn iokit_open(class: &str) -> bool {
    iokit_open_type(class, 0)
}

/// `kIOHIDLibUserClientConnectManager`: the connection IOHIDDeviceCreate opens.
const HID_LIB_CONNECT: u32 = 0x0048_4944;

/// Whether the HID user client (IOHIDLibUserClient) of any HID device of `class` (at most the
/// first 16) can be opened: one instance may refuse for its own reasons (an entitlement-gated
/// virtual device), so a sandbox that allows the class shows on another. Only the connection,
/// closed at once: the device itself is never opened (for a keyboard that would make macOS ask
/// for Input Monitoring) and no report is read.
pub fn iokit_open_hid(class: &str) -> bool {
    let Ok(c) = CString::new(class) else {
        return false;
    };
    let mut it: MachPort = 0;
    // SAFETY: c is NUL-terminated; the call consumes the matching dictionary; it is an out.
    if unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(c.as_ptr()), &mut it) } != 0 {
        return false;
    }
    let mut opened = false;
    for _ in 0..16 {
        // SAFETY: it is the iterator from above.
        let s = unsafe { IOIteratorNext(it) };
        if s == 0 {
            break;
        }
        let mut conn: MachPort = 0;
        // SAFETY: s valid, conn a valid out pointer; both released once.
        unsafe {
            if IOServiceOpen(s, mach_task_self_, HID_LIB_CONNECT, &mut conn) == 0 {
                IOServiceClose(conn);
                opened = true;
            }
            IOObjectRelease(s);
        }
        if opened {
            break;
        }
    }
    // SAFETY: the iterator, released once.
    unsafe { IOObjectRelease(it) };
    opened
}

fn iokit_open_type(class: &str, ty: u32) -> bool {
    let Some(s) = service(class) else {
        return false;
    };
    let mut conn: MachPort = 0;
    // SAFETY: s valid, conn a valid out pointer.
    let kr = unsafe { IOServiceOpen(s, mach_task_self_, ty, &mut conn) };
    // SAFETY: owned, released once; conn only when the open succeeded.
    unsafe {
        if kr == 0 {
            IOServiceClose(conn);
        }
        IOObjectRelease(s);
    }
    kr == 0
}

/// Whether getaddrinfo answers `name` (through the Mac's resolver: mDNSResponder, DNS).
pub fn resolves(name: &str) -> bool {
    let Ok(n) = CString::new(name) else {
        return false;
    };
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    // SAFETY: n is NUL-terminated, no hints, res a valid out pointer.
    let rc = unsafe { libc::getaddrinfo(n.as_ptr(), std::ptr::null(), std::ptr::null(), &mut res) };
    if rc == 0 && !res.is_null() {
        // SAFETY: the list getaddrinfo returned.
        unsafe { libc::freeaddrinfo(res) };
        return true;
    }
    false
}

unsafe extern "C" {
    fn sandbox_check(
        pid: libc::pid_t,
        operation: *const c_char,
        ty: libc::c_int,
        ...
    ) -> libc::c_int;
    static SANDBOX_CHECK_NO_REPORT: libc::c_int;
}

/// Whether this process's own sandbox allows `operation` (an operation without a filter, such
/// as `device-microphone`): the sandbox's verdict only, nothing is opened or recorded, and no
/// privacy (TCC) service is asked.
pub fn own_sandbox_allows(operation: &str) -> bool {
    let Ok(op) = CString::new(operation) else {
        return false;
    };
    // SAFETY: our own pid, a NUL-terminated operation, no filter argument.
    let r = unsafe { sandbox_check(libc::getpid(), op.as_ptr(), SANDBOX_CHECK_NO_REPORT) };
    // 1 is denied; 0 allowed; anything else (an operation the sandbox does not know) counts as
    // allowed, so a deny probe fails rather than passing on an error
    r != 1
}

/// Whether property `prop` of the IOKit registry root is readable.
pub fn iokit_root_property(prop: &str) -> bool {
    // SAFETY: the default main port.
    let root = unsafe { IORegistryGetRootEntry(0) };
    if root == 0 {
        return false;
    }
    let Some(k) = cfstr(prop) else {
        // SAFETY: root from IORegistryGetRootEntry.
        unsafe { IOObjectRelease(root) };
        return false;
    };
    // SAFETY: root and k are valid.
    let v = unsafe { IORegistryEntryCreateCFProperty(root, k, std::ptr::null(), 0) };
    // SAFETY: owned objects, released once.
    unsafe {
        CFRelease(k);
        IOObjectRelease(root);
        if !v.is_null() {
            CFRelease(v);
        }
    }
    !v.is_null()
}

/// Whether property `prop` is found anywhere below the registry root (IOService plane,
/// recursive): the way a program finds a property without knowing its class.
pub fn iokit_search_property(prop: &str) -> bool {
    // SAFETY: the default main port.
    let root = unsafe { IORegistryGetRootEntry(0) };
    if root == 0 {
        return false;
    }
    let Some(k) = cfstr(prop) else {
        // SAFETY: root from IORegistryGetRootEntry.
        unsafe { IOObjectRelease(root) };
        return false;
    };
    const ITERATE_RECURSIVELY: u32 = 1;
    // SAFETY: root and k are valid; the plane name is a NUL-terminated literal.
    let v = unsafe {
        IORegistryEntrySearchCFProperty(
            root,
            c"IOService".as_ptr(),
            k,
            std::ptr::null(),
            ITERATE_RECURSIVELY,
        )
    };
    // SAFETY: owned objects, released once.
    unsafe {
        CFRelease(k);
        IOObjectRelease(root);
        if !v.is_null() {
            CFRelease(v);
        }
    }
    !v.is_null()
}

/// How many NVRAM variables are readable (IODTNVRAM's properties, read in bulk).
pub fn nvram_variables() -> isize {
    let Some(s) = service("IODTNVRAM") else {
        return 0;
    };
    let mut props: CFTypeRef = std::ptr::null();
    // SAFETY: s is valid; props is a valid out pointer, owned on success.
    let kr = unsafe { IORegistryEntryCreateCFProperties(s, &mut props, std::ptr::null(), 0) };
    // SAFETY: s from service(), released once.
    unsafe { IOObjectRelease(s) };
    if kr != 0 || props.is_null() {
        return 0;
    }
    // SAFETY: props is a CFDictionary we own.
    let n = unsafe { CFDictionaryGetCount(props) };
    // SAFETY: released once.
    unsafe { CFRelease(props) };
    n
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecTrustSettingsCopyCertificates(domain: u32, certs: *mut CFTypeRef) -> i32;
    fn SecItemExport(
        item: CFTypeRef,
        format: u32,
        flags: u32,
        params: *const c_void,
        data: *mut CFTypeRef,
    ) -> i32;
    fn SecItemCopyMatching(query: CFTypeRef, result: *mut CFTypeRef) -> i32;
    fn SecKeychainSetUserInteractionAllowed(allowed: bool) -> i32;
    static kSecClass: CFTypeRef;
    static kSecClassGenericPassword: CFTypeRef;
    static kSecAttrService: CFTypeRef;
    static kSecMatchLimit: CFTypeRef;
    static kSecMatchLimitOne: CFTypeRef;
    static kSecUseAuthenticationUI: CFTypeRef;
    static kSecUseAuthenticationUIFail: CFTypeRef;
}

/// How many certificates of a trust settings domain (SecTrustSettingsDomain: 0 user, 1 admin,
/// 2 system) are readable and export as DER: what Wine's crypt32 (unixlib.c load_root_certs)
/// imported into the Windows root store. Counts only; no certificate is kept or shown.
pub fn trust_roots(domain: u32) -> usize {
    trust_roots_der(domain).map_or(0, |c| c.len())
}

/// The certificates of a trust settings domain as DER, in the Security framework's order, as
/// crypt32's `load_root_certs` exported them (`SecItemExport`, kSecFormatX509Cert); None when
/// the domain cannot be read. Used unconfined by the controller for the system domain only
/// (hostroots.rs); a domain without trust settings answers an error, so None.
pub fn trust_roots_der(domain: u32) -> Option<Vec<Vec<u8>>> {
    const X509_CERT: u32 = 9; // kSecFormatX509Cert
    let mut certs: CFTypeRef = std::ptr::null();
    // SAFETY: certs is a valid out pointer, owned on success.
    if unsafe { SecTrustSettingsCopyCertificates(domain, &mut certs) } != 0 || certs.is_null() {
        return None;
    }
    let mut out = Vec::new();
    // SAFETY: certs is a CFArray we own.
    let count = unsafe { CFArrayGetCount(certs) };
    for i in 0..count {
        let mut der: CFTypeRef = std::ptr::null();
        // SAFETY: i is in range; the element is a SecCertificateRef owned by the array; der is
        // a valid out pointer, owned on success.
        let st = unsafe {
            SecItemExport(
                CFArrayGetValueAtIndex(certs, i),
                X509_CERT,
                0,
                std::ptr::null(),
                &mut der,
            )
        };
        if st == 0 && !der.is_null() {
            // SAFETY: der is a CFData we own; its bytes are valid for its length until released.
            let bytes = unsafe {
                let len = CFDataGetLength(der);
                let p = CFDataGetBytePtr(der);
                if p.is_null() || len <= 0 {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(p, len as usize).to_vec()
                }
            };
            if !bytes.is_empty() {
                out.push(bytes);
            }
            // SAFETY: released once.
            unsafe { CFRelease(der) };
        }
    }
    // SAFETY: released once.
    unsafe { CFRelease(certs) };
    Some(out)
}

/// The OSStatus of a keychain search for a generic password of `service`: existence only (no
/// attributes, no data returned) and never with UI (kSecUseAuthenticationUIFail: a locked
/// keychain answers an error instead of asking for its password; and the legacy keychain's
/// user interaction is switched off for the process first). 0 means such an item exists and is
/// reachable. Only the self-test's confined deny probe calls it: an unsandboxed process gets -1
/// and nothing is asked (a person's keychain is never searched from outside the sandbox).
pub fn keychain_search_status(service: &str) -> i32 {
    // SAFETY: our own pid, no operation: 1 when the process is sandboxed.
    if unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) } != 1 {
        return -1;
    }
    // SAFETY: a process-wide switch of the legacy keychain API; the probe exits right after.
    unsafe { SecKeychainSetUserInteractionAllowed(false) };
    let Some(svc) = cfstr(service) else {
        return -1;
    };
    // SAFETY: the keys and values are the framework's constants and our string; the dictionary
    // copies (retains) them; everything created here is released once.
    unsafe {
        let keys = [
            kSecClass,
            kSecAttrService,
            kSecMatchLimit,
            kSecUseAuthenticationUI,
        ];
        let values = [
            kSecClassGenericPassword,
            svc,
            kSecMatchLimitOne,
            kSecUseAuthenticationUIFail,
        ];
        let q = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            keys.len() as isize,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        CFRelease(svc);
        if q.is_null() {
            return -1;
        }
        let st = SecItemCopyMatching(q, std::ptr::null_mut());
        CFRelease(q);
        st
    }
}
