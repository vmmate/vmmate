//! The base-macOS C APIs, declared by hand: CoreFoundation (owned references released on
//! drop), Security (P-256 ECDSA verification, static code validation), CommonCrypto (SHA-256),
//! libcompression (raw DEFLATE) and libz (CRC-32).

#![allow(
    non_upper_case_globals,
    non_camel_case_types,
    reason = "Apple framework symbols and C types keep their C names"
)]

use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::parse_major_minor;

pub type CFTypeRef = *const c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFIndex = c_long;
pub type CFStringRef = *const c_void;
pub type CFDataRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFErrorRef = *const c_void;
pub type CFURLRef = *const c_void;
pub type CFNumberRef = *const c_void;
pub type Boolean = u8;
pub type OSStatus = i32;
pub type SecKeyRef = *const c_void;
pub type SecStaticCodeRef = *const c_void;
pub type SecRequirementRef = *const c_void;
pub type SecCSFlags = u32;

const kCFStringEncodingUTF8: u32 = 0x0800_0100;
const kCFNumberSInt64Type: CFIndex = 4;
const kCFNumberSInt32Type: CFIndex = 3;

#[repr(C)]
pub struct CFDictionaryKeyCallBacks {
    _private: [u8; 0],
}
#[repr(C)]
pub struct CFDictionaryValueCallBacks {
    _private: [u8; 0],
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    pub static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
    pub static kCFBooleanTrue: CFTypeRef;
    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, len: CFIndex) -> CFDataRef;
    pub fn CFDataGetLength(d: CFDataRef) -> CFIndex;
    pub fn CFDataGetBytePtr(d: CFDataRef) -> *const u8;
    pub fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        len: CFIndex,
        encoding: u32,
        external: Boolean,
    ) -> CFStringRef;
    pub fn CFStringGetLength(s: CFStringRef) -> CFIndex;
    pub fn CFStringGetMaximumSizeForEncoding(len: CFIndex, encoding: u32) -> CFIndex;
    pub fn CFStringGetCString(
        s: CFStringRef,
        buf: *mut c_char,
        size: CFIndex,
        encoding: u32,
    ) -> Boolean;
    pub fn CFDictionaryCreate(
        alloc: CFAllocatorRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        n: CFIndex,
        kcb: *const CFDictionaryKeyCallBacks,
        vcb: *const CFDictionaryValueCallBacks,
    ) -> CFDictionaryRef;
    pub fn CFDictionaryGetValue(d: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    pub fn CFNumberCreate(alloc: CFAllocatorRef, ty: CFIndex, value: *const c_void) -> CFNumberRef;
    pub fn CFNumberGetValue(n: CFNumberRef, ty: CFIndex, out: *mut c_void) -> Boolean;
    pub fn CFErrorCopyDescription(e: CFErrorRef) -> CFStringRef;
    pub fn CFURLCreateFromFileSystemRepresentation(
        alloc: CFAllocatorRef,
        buf: *const u8,
        len: CFIndex,
        is_dir: Boolean,
    ) -> CFURLRef;
    pub fn CFGetTypeID(cf: CFTypeRef) -> c_ulong;
    pub fn CFStringGetTypeID() -> c_ulong;
    pub fn CFNumberGetTypeID() -> c_ulong;
    pub fn CFDataGetTypeID() -> c_ulong;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    pub static kSecAttrKeyType: CFStringRef;
    pub static kSecAttrKeyTypeECSECPrimeRandom: CFStringRef;
    pub static kSecAttrKeyClass: CFStringRef;
    pub static kSecAttrKeyClassPublic: CFStringRef;
    pub static kSecAttrKeySizeInBits: CFStringRef;
    pub static kSecKeyAlgorithmECDSASignatureMessageX962SHA256: CFStringRef;
    pub static kSecCodeInfoFlags: CFStringRef;
    pub static kSecCodeInfoTeamIdentifier: CFStringRef;
    pub static kSecCodeInfoIdentifier: CFStringRef;
    /// The code directory hash (cdhash) of the main executable, a CFData.
    pub static kSecCodeInfoUnique: CFStringRef;
    pub fn SecKeyCreateWithData(
        data: CFDataRef,
        attrs: CFDictionaryRef,
        err: *mut CFErrorRef,
    ) -> SecKeyRef;
    pub fn SecKeyVerifySignature(
        key: SecKeyRef,
        alg: CFStringRef,
        signed: CFDataRef,
        sig: CFDataRef,
        err: *mut CFErrorRef,
    ) -> Boolean;
    pub fn SecKeyCreateRandomKey(attrs: CFDictionaryRef, err: *mut CFErrorRef) -> SecKeyRef;
    pub fn SecKeyCopyPublicKey(key: SecKeyRef) -> SecKeyRef;
    pub fn SecKeyCopyExternalRepresentation(key: SecKeyRef, err: *mut CFErrorRef) -> CFDataRef;
    pub fn SecKeyCreateSignature(
        key: SecKeyRef,
        alg: CFStringRef,
        data: CFDataRef,
        err: *mut CFErrorRef,
    ) -> CFDataRef;
    pub fn SecStaticCodeCreateWithPath(
        path: CFURLRef,
        flags: SecCSFlags,
        code: *mut SecStaticCodeRef,
    ) -> OSStatus;
    pub fn SecRequirementCreateWithString(
        text: CFStringRef,
        flags: SecCSFlags,
        req: *mut SecRequirementRef,
    ) -> OSStatus;
    pub fn SecStaticCodeCheckValidityWithErrors(
        code: SecStaticCodeRef,
        flags: SecCSFlags,
        req: SecRequirementRef,
        errors: *mut CFErrorRef,
    ) -> OSStatus;
    pub fn SecCodeCopySigningInformation(
        code: SecStaticCodeRef,
        flags: SecCSFlags,
        info: *mut CFDictionaryRef,
    ) -> OSStatus;
    /// The running process's own code object (a SecCodeRef, usable where a SecStaticCodeRef
    /// is taken by SecCodeCopySigningInformation). Reads the kernel's record: no prompt.
    pub fn SecCodeCopySelf(flags: SecCSFlags, code: *mut SecStaticCodeRef) -> OSStatus;
    /// The on-disk static code of a running code object (here: our own).
    pub fn SecCodeCopyStaticCode(
        code: SecStaticCodeRef,
        flags: SecCSFlags,
        static_code: *mut SecStaticCodeRef,
    ) -> OSStatus;
}

// libSystem: the kernel's code signing record of a process (xnu `sys/codesign.h`).
unsafe extern "C" {
    pub fn csops(pid: libc::pid_t, ops: c_uint, useraddr: *mut c_void, usersize: usize) -> c_int;
}

// CommonCrypto and libcompression are in libSystem; CRC-32 comes from libz.
unsafe extern "C" {
    fn CC_SHA256_Init(ctx: *mut [u32; 26]) -> c_int;
    fn CC_SHA256_Update(ctx: *mut [u32; 26], data: *const u8, len: u32) -> c_int;
    fn CC_SHA256_Final(md: *mut u8, ctx: *mut [u32; 26]) -> c_int;
}

#[repr(C)]
pub struct compression_stream {
    pub dst_ptr: *mut u8,
    pub dst_size: usize,
    pub src_ptr: *const u8,
    pub src_size: usize,
    pub state: *mut c_void,
}
pub const COMPRESSION_STREAM_DECODE: c_int = 1;
pub const COMPRESSION_STREAM_FINALIZE: c_int = 1;
/// Raw DEFLATE (RFC 1951), no zlib header: what zip's method 8 stores.
pub const COMPRESSION_ZLIB: c_int = 0x205;
pub const COMPRESSION_STATUS_OK: c_int = 0;
pub const COMPRESSION_STATUS_END: c_int = 1;

#[link(name = "compression")]
unsafe extern "C" {
    pub fn compression_stream_init(s: *mut compression_stream, op: c_int, alg: c_int) -> c_int;
    pub fn compression_stream_process(s: *mut compression_stream, flags: c_int) -> c_int;
    pub fn compression_stream_destroy(s: *mut compression_stream) -> c_int;
}

#[link(name = "z")]
unsafe extern "C" {
    fn crc32(crc: c_ulong, buf: *const u8, len: c_uint) -> c_ulong;
}

/// An owned CoreFoundation reference, released on drop.
pub struct Cf(pub CFTypeRef);

impl Cf {
    /// Takes ownership of a +1 reference; None for NULL.
    pub fn new(p: CFTypeRef) -> Option<Cf> {
        // (`then`, not `then_some`: the wrapper must never exist for NULL, its drop releases)
        (!p.is_null()).then(|| Cf(p))
    }
    pub fn data(bytes: &[u8]) -> Option<Cf> {
        // SAFETY: bytes is a valid slice; CFDataCreate copies it.
        Cf::new(unsafe { CFDataCreate(std::ptr::null(), bytes.as_ptr(), bytes.len() as CFIndex) })
    }
    pub fn string(s: &str) -> Option<Cf> {
        // SAFETY: s is valid UTF-8 of that length; the bytes are copied.
        Cf::new(unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                s.as_ptr(),
                s.len() as CFIndex,
                kCFStringEncodingUTF8,
                0,
            )
        })
    }
    pub fn int(v: i64) -> Option<Cf> {
        // SAFETY: v outlives the call; CFNumberCreate copies it.
        Cf::new(unsafe {
            CFNumberCreate(
                std::ptr::null(),
                kCFNumberSInt64Type,
                &v as *const i64 as *const c_void,
            )
        })
    }
    /// A dictionary of CF keys and values (retained by the dictionary).
    pub fn dict(pairs: &[(CFTypeRef, CFTypeRef)]) -> Option<Cf> {
        let keys: Vec<CFTypeRef> = pairs.iter().map(|p| p.0).collect();
        let vals: Vec<CFTypeRef> = pairs.iter().map(|p| p.1).collect();
        // SAFETY: both arrays hold `n` valid CF objects; the CFType callbacks retain them.
        Cf::new(unsafe {
            CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                vals.as_ptr(),
                pairs.len() as CFIndex,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        })
    }
    /// A file-system URL for `p`.
    pub fn url(p: &Path, is_dir: bool) -> Option<Cf> {
        let b = p.as_os_str().as_bytes();
        // SAFETY: b is a valid byte slice of that length.
        Cf::new(unsafe {
            CFURLCreateFromFileSystemRepresentation(
                std::ptr::null(),
                b.as_ptr(),
                b.len() as CFIndex,
                Boolean::from(is_dir),
            )
        })
    }
    pub fn bytes(&self) -> Vec<u8> {
        // SAFETY: self is a CFData (callers only call this on data they made or got as data).
        unsafe {
            let n = CFDataGetLength(self.0);
            let p = CFDataGetBytePtr(self.0);
            if p.is_null() || n <= 0 {
                return Vec::new();
            }
            std::slice::from_raw_parts(p, n as usize).to_vec()
        }
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: we own one reference to a non-NULL CF object.
        unsafe { CFRelease(self.0) }
    }
}

/// A borrowed CFString as a Rust string (None if it is not a string).
///
/// # Safety
/// `s` is NULL or a valid CoreFoundation object.
pub unsafe fn cf_to_string(s: CFTypeRef) -> Option<String> {
    if s.is_null() {
        return None;
    }
    // SAFETY: s is a valid CF object; its type is checked before string calls.
    unsafe {
        if CFGetTypeID(s) != CFStringGetTypeID() {
            return None;
        }
        let max =
            CFStringGetMaximumSizeForEncoding(CFStringGetLength(s), kCFStringEncodingUTF8) + 1;
        let mut buf = vec![0 as c_char; max.max(1) as usize];
        if CFStringGetCString(s, buf.as_mut_ptr(), max, kCFStringEncodingUTF8) == 0 {
            return None;
        }
        Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
    }
}

/// A borrowed CFData's bytes (None if it is not data).
///
/// # Safety
/// `d` is NULL or a valid CoreFoundation object.
pub unsafe fn cf_to_data(d: CFTypeRef) -> Option<Vec<u8>> {
    if d.is_null() {
        return None;
    }
    // SAFETY: d is a valid CF object; its type is checked before the data calls.
    unsafe {
        if CFGetTypeID(d) != CFDataGetTypeID() {
            return None;
        }
        let n = CFDataGetLength(d);
        let p = CFDataGetBytePtr(d);
        if p.is_null() || n <= 0 {
            return Some(Vec::new());
        }
        Some(std::slice::from_raw_parts(p, n as usize).to_vec())
    }
}

/// A borrowed CFNumber as u32.
///
/// # Safety
/// `n` is NULL or a valid CoreFoundation object.
pub unsafe fn cf_to_u32(n: CFTypeRef) -> Option<u32> {
    if n.is_null() {
        return None;
    }
    let mut v: i32 = 0;
    // SAFETY: n is a valid CF object; its type is checked first; v is a valid out-pointer.
    unsafe {
        if CFGetTypeID(n) != CFNumberGetTypeID() {
            return None;
        }
        if CFNumberGetValue(n, kCFNumberSInt32Type, &mut v as *mut i32 as *mut c_void) == 0 {
            return None;
        }
    }
    Some(v as u32)
}

/// The text of an owned CFError (consumed).
pub fn cf_error_text(e: CFErrorRef) -> String {
    let Some(e) = Cf::new(e) else {
        return "unknown error".into();
    };
    // SAFETY: e is a valid CFError.
    let d = Cf::new(unsafe { CFErrorCopyDescription(e.0) });
    // SAFETY: d is a CFString we own.
    d.and_then(|d| unsafe { cf_to_string(d.0) })
        .unwrap_or_else(|| "unknown error".into())
}

pub struct Sha256([u32; 26]);

impl Sha256 {
    pub fn new() -> Sha256 {
        let mut ctx = [0u32; 26];
        // SAFETY: ctx is at least as large as CC_SHA256_CTX (104 bytes).
        unsafe { CC_SHA256_Init(&mut ctx) };
        Sha256(ctx)
    }
    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = data.len().min(1 << 30);
            // SAFETY: data[..n] is initialized and n fits u32.
            unsafe { CC_SHA256_Update(&mut self.0, data.as_ptr(), n as u32) };
            data = &data[n..];
        }
    }
    pub fn finish(mut self) -> [u8; 32] {
        let mut md = [0u8; 32];
        // SAFETY: md has the 32 bytes CC_SHA256_Final writes.
        unsafe { CC_SHA256_Final(md.as_mut_ptr(), &mut self.0) };
        md
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Sha256::new()
    }
}

/// CRC-32 (zip's), continued from `crc`.
pub fn crc32_update(crc: u32, mut data: &[u8]) -> u32 {
    let mut c = crc as c_ulong;
    while !data.is_empty() {
        let n = data.len().min(1 << 30);
        // SAFETY: data[..n] is initialized and n fits c_uint.
        c = unsafe { crc32(c, data.as_ptr(), n as c_uint) };
        data = &data[n..];
    }
    c as u32
}

/// macOS's product version (`kern.osproductversion`, e.g. "27.2") as (major, minor).
pub fn macos_version() -> Option<(u32, u32)> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: the name is NUL-terminated; buf/len describe a writable buffer.
    let r = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    let s = std::str::from_utf8(&buf[..len])
        .ok()?
        .trim_end_matches('\0');
    parse_major_minor(s)
}
