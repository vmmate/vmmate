//! The GPU identity the desktop process needs, computed natively.
//!
//! The desktop process enumerates the display devices once per boot (win32u
//! `lock_display_devices(force)`), and for that win32u created a Vulkan instance (MoltenVK
//! plus Apple's Metal driver, under Rosetta) only to read the GPU's Vulkan device UUID, PCI
//! ids and device-local memory: ~25 ms of the desktop's ~190 ms to idle, 2.4 MB, 0.03 CPU-s.
//! D3DKMT later matches adapters to Vulkan devices by that UUID (an app's own
//! MoltenVK must report the same one), so it has to be exact. MoltenVK 1.4 builds it from
//! Metal facts: vendor 0x106b; device id = OS major << 24 + OS minor << 16 + highest Mac GPU
//! family << 8 + highest Apple GPU family (`getHighestGPUCapability`, the minor from the
//! float `major + minor/100 + patch/10000` as MoltenVK computes it); UUID = vendor, device id
//! and a DJB2 hash of the device's location fields, each big-endian
//! (`populateDeviceIDProperties`, `mvkGetLocationID`); memory = `hw.memsize` for unified
//! memory (`getVRAMSize`). The controller computes the same natively (Metal loaded on
//! demand, once per OS build) and hands it to win32u in `VMMATE_GPU` (engine patch 0019),
//! which then skips the Vulkan instance.
//!
//! Exactness is checked, not assumed: `engine_warm` asks the engine's own MoltenVK (through
//! vmmate-warm, x86_64, in the sandbox) for the same facts and records a match per engine;
//! only an engine whose MoltenVK agreed on this Mac gets `VMMATE_GPU`. Anything else keeps
//! Wine's Vulkan path.

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Environment variable win32u reads (patch 0019).
pub const ENV: &str = "VMMATE_GPU";

/// One GPU as win32u's `get_vulkan_gpus` would list it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub vendor: u32,
    pub device: u32,
    pub uuid: [u8; 16],
    pub memory: u64,
    pub name: String,
}

impl Identity {
    /// `vendor:device:uuid:memory:name` (hex, hex, 32 hex digits, decimal, the rest).
    pub fn line(&self) -> String {
        let uuid: String = self.uuid.iter().map(|b| format!("{b:02x}")).collect();
        format!(
            "{:x}:{:x}:{uuid}:{}:{}",
            self.vendor, self.device, self.memory, self.name
        )
    }

    pub fn parse(s: &str) -> Option<Identity> {
        let mut it = s.trim_end_matches('\n').splitn(5, ':');
        let vendor = u32::from_str_radix(it.next()?, 16).ok()?;
        let device = u32::from_str_radix(it.next()?, 16).ok()?;
        let hex = it.next()?;
        if hex.len() != 32 {
            return None;
        }
        let mut uuid = [0u8; 16];
        for (i, b) in uuid.iter_mut().enumerate() {
            *b = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
        }
        let memory = it.next()?.parse().ok()?;
        let name = it.next()?.to_string();
        valid_name(&name).then_some(Identity {
            vendor,
            device,
            uuid,
            memory,
            name,
        })
    }
}

/// Names win32u gets: printable ASCII, at most 255 bytes (Vulkan's deviceName size).
fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 255 && n.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// MoltenVK's `getHighestGPUCapability` for macOS: (OS major, minor) from the float version
/// it builds, Mac family 2 (MoltenVK sets Mac1/Mac2 for every macOS build), the highest
/// Apple family.
pub fn device_id(os: (u32, u32, u32), apple_family: u8) -> u32 {
    let v: f32 = os.0 as f32 + (os.1 as f32 / 100.0f32) + (os.2 as f32 / 10000.0f32);
    let maj = v.trunc();
    let min = v - maj; // modff: exact
    let os_maj = maj as u8 as u32;
    let os_min = (min * 100.0f32) as u8 as u32;
    (os_maj << 24) + (os_min << 16) + (2u32 << 8) + apple_family as u32
}

/// MoltenVK's `mvkGetLocationID`: DJB2 steps (seed 0) over location, location number,
/// peer group id and peer index.
pub fn location_id(location: u64, number: u64, peer_group: u64, peer_index: u32) -> u64 {
    [location, number, peer_group, peer_index as u64]
        .iter()
        .fold(0u64, |h, &v| (h << 5).wrapping_add(h) ^ v)
}

pub fn uuid(vendor: u32, device: u32, location: u64) -> [u8; 16] {
    let mut u = [0u8; 16];
    u[0..4].copy_from_slice(&vendor.to_be_bytes());
    u[4..8].copy_from_slice(&device.to_be_bytes());
    u[8..16].copy_from_slice(&location.to_be_bytes());
    u
}

fn sysctl_bytes(name: &CStr) -> Option<Vec<u8>> {
    let mut len = 0usize;
    // SAFETY: size query with a NUL-terminated name.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || len == 0
        || len > 4096
    {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` holds `len` writable bytes.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    buf.truncate(len);
    Some(buf)
}

fn sysctl_str(name: &CStr) -> Option<String> {
    let b = sysctl_bytes(name)?;
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8(b[..n].to_vec()).ok()
}

fn sysctl_u64(name: &CStr) -> Option<u64> {
    let b = sysctl_bytes(name)?;
    Some(u64::from_ne_bytes(b.get(..8)?.try_into().ok()?))
}

/// "27.0.1" -> (27, 0, 1), as `-[NSProcessInfo operatingSystemVersion]` reports it.
pub fn parse_os_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut it = s.trim().split('.');
    let maj = it.next()?.parse().ok()?;
    let min = it.next().map_or(Some(0), |x| x.parse().ok())?;
    let patch = it.next().map_or(Some(0), |x| x.parse().ok())?;
    Some((maj, min, patch))
}

// ---- Metal, loaded on demand (the controller does not link it) ----

type Id = *mut c_void;
type Sel = *const c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

fn sel(name: &CStr) -> Sel {
    // SAFETY: NUL-terminated selector name.
    unsafe { sel_registerName(name.as_ptr()) }
}

fn send_u64(obj: Id, s: &CStr) -> u64 {
    // SAFETY: objc_msgSend through the exact signature of a getter returning an integer.
    let f: unsafe extern "C" fn(Id, Sel) -> u64 =
        unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    // SAFETY: `obj` is a live object; the selector names an integer getter (the type of `f`)
    unsafe { f(obj, sel(s)) }
}

fn send_bool(obj: Id, s: &CStr) -> bool {
    // SAFETY: objc_msgSend through the exact signature of a BOOL getter.
    let f: unsafe extern "C" fn(Id, Sel) -> bool =
        unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    // SAFETY: `obj` is a live object; the selector names a BOOL getter (the type of `f`)
    unsafe { f(obj, sel(s)) }
}

fn send_bool_i64(obj: Id, s: &CStr, arg: i64) -> bool {
    // SAFETY: objc_msgSend through the exact signature of `-(BOOL)x:(NSInteger)`.
    let f: unsafe extern "C" fn(Id, Sel, i64) -> bool =
        unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    // SAFETY: `obj` is a live object; the selector takes one NSInteger and returns BOOL
    unsafe { f(obj, sel(s), arg) }
}

fn responds(obj: Id, s: &CStr) -> bool {
    // SAFETY: -[NSObject respondsToSelector:] takes a SEL, returns BOOL.
    let f: unsafe extern "C" fn(Id, Sel, Sel) -> bool =
        unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    // SAFETY: `obj` is a live object; respondsToSelector: matches `f`'s type
    unsafe { f(obj, sel(c"respondsToSelector:"), sel(s)) }
}

/// The system GPU as MoltenVK would describe it, computed here. None when Metal has not
/// exactly one device, the device is not an Apple GPU with unified memory, or a fact is
/// missing.
pub fn native() -> Option<Identity> {
    // SAFETY: dlopen/dlsym of a system framework; the handle stays open for the process.
    let copy_all: unsafe extern "C" fn() -> Id = unsafe {
        let h = libc::dlopen(
            c"/System/Library/Frameworks/Metal.framework/Metal".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if h.is_null() {
            return None;
        }
        let f = libc::dlsym(h, c"MTLCopyAllDevices".as_ptr());
        if f.is_null() {
            return None;
        }
        std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> Id>(f)
    };
    // SAFETY: an autorelease pool around the Objective-C calls; popped below.
    let pool = unsafe { objc_autoreleasePoolPush() };
    let r = (|| {
        // SAFETY: returns a +1 NSArray of MTLDevice.
        let all = unsafe { copy_all() };
        if all.is_null() {
            return None;
        }
        let count = send_u64(all, c"count");
        let dev = if count == 1 {
            // SAFETY: -[NSArray objectAtIndex:] with an index < count.
            let f: unsafe extern "C" fn(Id, Sel, u64) -> Id =
                unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
            // SAFETY: `all` is a live NSArray with count == 1, so index 0 exists
            unsafe { f(all, sel(c"objectAtIndex:"), 0) }
        } else {
            std::ptr::null_mut()
        };
        let id = (!dev.is_null()).then(|| identity_of(dev)).flatten();
        // SAFETY: releases the +1 array (its device is released with it; not used after).
        let f: unsafe extern "C" fn(Id, Sel) =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        // SAFETY: `all` is the +1 array copied above, released once here
        unsafe { f(all, sel(c"release")) };
        id
    })();
    // SAFETY: pops the pool pushed above.
    unsafe { objc_autoreleasePoolPop(pool) };
    r
}

fn identity_of(dev: Id) -> Option<Identity> {
    if !responds(dev, c"supportsFamily:") || !responds(dev, c"location") {
        return None;
    }
    // MoltenVK's macOS heap is hw.memsize only with unified memory.
    if !send_bool(dev, c"hasUnifiedMemory") {
        return None;
    }
    // MTLGPUFamilyApple1..Apple9 = 1001..1009 (MoltenVK: isAppleGPU = supportsApple1)
    let apple = (1..=9u8)
        .rev()
        .find(|n| send_bool_i64(dev, c"supportsFamily:", 1000 + *n as i64))?;
    let location = location_id(
        send_u64(dev, c"location"),
        send_u64(dev, c"locationNumber"),
        send_u64(dev, c"peerGroupID"),
        send_u64(dev, c"peerIndex") as u32,
    );
    let os = parse_os_version(&sysctl_str(c"kern.osproductversion")?)?;
    let vendor = 0x106b;
    let device = device_id(os, apple);
    // -[MTLDevice name] -> UTF8String
    let name_obj = {
        let f: unsafe extern "C" fn(Id, Sel) -> Id =
            // SAFETY: objc_msgSend cast to the exact signature of an object getter
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        // SAFETY: -[MTLDevice name] returns an autoreleased NSString.
        unsafe { f(dev, sel(c"name")) }
    };
    if name_obj.is_null() {
        return None;
    }
    let f: unsafe extern "C" fn(Id, Sel) -> *const c_char =
        // SAFETY: objc_msgSend cast to the exact signature of `-(const char *)UTF8String`
        unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
    // SAFETY: -[NSString UTF8String] returns a NUL-terminated string valid in this pool.
    let p = unsafe { f(name_obj, sel(c"UTF8String")) };
    if p.is_null() {
        return None;
    }
    // SAFETY: NUL-terminated, see above.
    let name = unsafe { CStr::from_ptr(p) }.to_str().ok()?.to_string();
    let name = truncate_name(&name);
    if !valid_name(&name) {
        return None;
    }
    Some(Identity {
        vendor,
        device,
        uuid: uuid(vendor, device, location),
        memory: sysctl_u64(c"hw.memsize")?,
        name,
    })
}

/// Vulkan's deviceName holds 255 bytes (MoltenVK copies with strlcpy).
fn truncate_name(n: &str) -> String {
    let mut end = n.len().min(255);
    while !n.is_char_boundary(end) {
        end -= 1;
    }
    n[..end].to_string()
}

/// Key of facts the identity depends on that can change on this Mac: the OS build.
fn host_key() -> String {
    let parts = [
        sysctl_str(c"kern.osversion").unwrap_or_default(),
        sysctl_str(c"kern.osproductversion").unwrap_or_default(),
        sysctl_str(c"hw.model").unwrap_or_default(),
        sysctl_u64(c"hw.memsize").unwrap_or_default().to_string(),
    ];
    crate::util::sha256_hex(parts.join("|").as_bytes())[..16].to_string()
}

fn dir(home: &Path) -> PathBuf {
    home.join("cache/gpu-identity")
}

static NATIVE: Mutex<Option<(String, Option<Identity>)>> = Mutex::new(None);

/// The native identity, cached per OS build (in memory and under `<home>/cache`).
pub fn cached_native(home: &Path) -> Option<Identity> {
    let key = host_key();
    let mut c = NATIVE.lock().ok()?;
    if let Some((k, v)) = c.as_ref()
        && *k == key
    {
        return v.clone();
    }
    let file = dir(home).join(format!("native-{key}"));
    let v = std::fs::read_to_string(&file)
        .ok()
        .and_then(|s| Identity::parse(&s))
        .or_else(|| {
            let id = native()?;
            let _ = std::fs::create_dir_all(dir(home));
            let tmp = file.with_extension(format!("tmp{}", std::process::id()));
            if std::fs::write(&tmp, id.line()).is_ok() {
                let _ = std::fs::rename(&tmp, &file);
            }
            Some(id)
        });
    *c = Some((key, v.clone()));
    v
}

/// A MoltenVK larger than this is not hashed (no record by content, see [`mvk_key`]).
const MVK_MAX_BYTES: u64 = 256 << 20;

static MVK_KEYS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// The key of the per-content record for MoltenVK library `lib` on this Mac: the OS build
/// ([`host_key`]) and the library's SHA-256. What the engine's MoltenVK reports depends on
/// that library and this Mac only, so every engine install carrying the same library
/// (a lane engine, a reinstalled reference engine: new inodes, new [`engine`] identity)
/// shares one check. Hashed once per file version per process (cached by path, device,
/// inode, size and mtime); None for a missing, non-regular or oversized file.
fn mvk_key(lib: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(lib).ok()?;
    if !m.is_file() || m.len() > MVK_MAX_BYTES {
        return None;
    }
    // nanosecond mtime and ctime: an in-place rewrite within the same second is seen too
    let stat = format!(
        "{}|{}:{}:{}:{}.{}:{}.{}",
        lib.display(),
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec()
    );
    if let Some((_, k)) = MVK_KEYS.lock().ok()?.iter().find(|(s, _)| *s == stat) {
        return Some(k.clone());
    }
    let sha = crate::util::sha256_file(lib).ok()?;
    let key = format!("{}-{}", host_key(), &sha[..32]);
    let mut c = MVK_KEYS.lock().ok()?;
    // a long-lived controller sees a handful of engines; never grows without bound
    if c.len() >= 64 {
        c.clear();
    }
    c.push((stat, key.clone()));
    Some(key)
}

/// A record ("match\n" or "mismatch\n") is never longer than this.
const RECORD_MAX: u64 = 64;

/// Write record `name` atomically: a temporary unique to this process and call (pid plus a
/// counter: two threads never share one), created new and never through a link, renamed over
/// the record.
fn write_record(home: &Path, name: &str, ok: bool) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let _ = std::fs::create_dir_all(dir(home));
    let file = dir(home).join(name);
    let tmp = file.with_extension(format!(
        "tmp{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o644)
        .open(&tmp)
        .and_then(|mut f| f.write_all(if ok { b"match\n" } else { b"mismatch\n" }));
    match written {
        // (create_new failed on an existing path: not ours, leave it)
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(()) => {
            if std::fs::rename(&tmp, &file).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

/// Record `name`'s bytes (at most [`RECORD_MAX`]), never through a link; None when absent.
fn read_record(home: &Path, name: &str) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir(home).join(name))
        .ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut v = Vec::new();
    f.take(RECORD_MAX).read_to_end(&mut v).ok()?;
    Some(v)
}

/// Record what an engine's MoltenVK reported (`moltenvk`: vmmate-warm's line) against the
/// native identity, per engine install and per MoltenVK library content (`lib`, the library
/// that reported it). Only a match lets launches skip the Vulkan instance; the result is
/// kept either way so the check runs once.
pub fn record_check(
    home: &Path,
    engine: &str,
    lib: &Path,
    moltenvk: Option<&str>,
) -> serde_json::Value {
    let native = cached_native(home);
    let mvk = moltenvk.and_then(Identity::parse);
    let ok = native.is_some() && native == mvk;
    write_record(home, &format!("engine-{engine}"), ok);
    if let Some(k) = mvk_key(lib) {
        write_record(home, &format!("mvk-{k}"), ok);
    }
    serde_json::json!({
        "native": native.map(|i| i.line()),
        "moltenvk": moltenvk,
        "match": ok,
    })
}

/// Whether `record_check` ran for this engine install.
pub fn checked(home: &Path, engine: &str) -> bool {
    dir(home).join(format!("engine-{engine}")).is_file()
}

/// The identity to give environments of an engine: the native one, if that engine's
/// MoltenVK agreed with the native computation on this Mac (`engine_warm`). An engine install
/// without its own record takes the record of its MoltenVK library's content (`lib`, see
/// [`mvk_key`]) and keeps it as its own; its own record, match or mismatch, always wins.
/// gpu-test-gated: Metal only when engine_warm recorded "match" under <home>/cache/gpu-identity and the per-OS-build native cache is missing: unit tests use fresh homes; the real-home live tests (tests/destroy_live.rs) are guarded
pub fn for_engine(home: &Path, engine: &str, lib: &Path) -> Option<Identity> {
    let v = match read_record(home, &format!("engine-{engine}")) {
        Some(v) => v,
        None => {
            let v = read_record(home, &format!("mvk-{}", mvk_key(lib)?))?;
            write_record(home, &format!("engine-{engine}"), v == b"match\n");
            v
        }
    };
    if v != b"match\n" {
        return None;
    }
    cached_native(home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_like_moltenvk() {
        // measured: MoltenVK 1.4.0 on an M2 under macOS 27.0 reports 0x1b000208
        assert_eq!(device_id((27, 0, 0), 8), 0x1b00_0208);
        assert_eq!(device_id((27, 0, 1), 8), 0x1b00_0208);
        // the float arithmetic decides the minor (14.4 -> 14.04f -> 3.99.. -> 3? or 4)
        let v: f32 = 14.0 + 4.0 / 100.0;
        let expect = ((v - v.trunc()) * 100.0) as u8 as u32;
        assert_eq!(device_id((14, 4, 0), 9) >> 16 & 0xff, expect);
        assert_eq!(device_id((15, 10, 0), 9), (15 << 24) + (10 << 16) + 0x209);
    }

    #[test]
    fn uuid_layout() {
        assert_eq!(location_id(0, 0, 0, 0), 0);
        assert_eq!(location_id(1, 0, 0, 0), 33 * 33 * 33);
        let u = uuid(0x106b, 0x1b00_0208, 0);
        assert_eq!(u, [0, 0, 0x10, 0x6b, 0x1b, 0, 2, 8, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn line_round_trip_and_refusals() {
        let id = Identity {
            vendor: 0x106b,
            device: 0x1b00_0208,
            uuid: uuid(0x106b, 0x1b00_0208, 5),
            memory: 25_769_803_776,
            name: "Apple M2: Max".into(),
        };
        assert_eq!(Identity::parse(&id.line()), Some(id.clone()));
        assert!(Identity::parse("106b:1:00:1:x").is_none());
        assert!(Identity::parse("106b:1:0000106b1b0002080000000000000000:1:").is_none());
        assert!(Identity::parse("106b:1:0000106b1b0002080000000000000000:1:caf\u{e9}").is_none());
        assert_eq!(parse_os_version("27.0"), Some((27, 0, 0)));
        assert_eq!(parse_os_version("15.4.1"), Some((15, 4, 1)));
        assert_eq!(truncate_name(&"x".repeat(300)).len(), 255);
    }

    #[test]
    fn engines_share_the_check_of_their_moltenvk() {
        // cached_native falls back to native() (Metal) when the planted cache file cannot be
        // read: under the gpu-tests lock only, like every test that can reach Metal
        vmmate_gpulock::gpu_test_guard!();
        let home = std::env::temp_dir().join(format!("vmm-gpuid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(dir(&home)).unwrap();
        // the native identity cached as engine_warm leaves it (no Metal in this test)
        let fake = Identity {
            vendor: 0x106b,
            device: 0x1b00_0208,
            uuid: uuid(0x106b, 0x1b00_0208, 0),
            memory: 1 << 30,
            name: "Apple M-test".into(),
        };
        std::fs::write(
            dir(&home).join(format!("native-{}", host_key())),
            fake.line(),
        )
        .unwrap();
        let native = cached_native(&home).expect("native identity").line();
        let lib = |name: &str, body: &[u8]| {
            let p = home.join(name);
            std::fs::write(&p, body).unwrap();
            p
        };
        let a = lib("a.dylib", b"moltenvk 1.4");
        let a_copy = lib("a-copy.dylib", b"moltenvk 1.4");
        let b = lib("b.dylib", b"moltenvk 1.5");
        let rec = |e: &str| std::fs::read_to_string(dir(&home).join(format!("engine-{e}"))).ok();
        assert_eq!(record_check(&home, "e1", &a, Some(&native))["match"], true);
        assert!(checked(&home, "e1"));
        // another install with the same library content: matched without its own warm, and
        // the record kept as its own
        assert_eq!(
            for_engine(&home, "e2", &a_copy).map(|i| i.line()),
            Some(native.clone())
        );
        assert_eq!(rec("e2").as_deref(), Some("match\n"));
        // an unchecked library: nothing, and no record invented
        assert_eq!(for_engine(&home, "e3", &b), None);
        assert_eq!(rec("e3"), None);
        assert_eq!(for_engine(&home, "e3", &home.join("missing.dylib")), None);
        // a mismatch is shared too
        assert_eq!(
            record_check(&home, "e4", &b, Some("106b:1:x"))["match"],
            false
        );
        assert_eq!(for_engine(&home, "e5", &b), None);
        assert_eq!(rec("e5").as_deref(), Some("mismatch\n"));
        // an install's own record wins over its library's
        std::fs::write(dir(&home).join("engine-e6"), "mismatch\n").unwrap();
        assert_eq!(for_engine(&home, "e6", &a), None);
        // a record that is a link is not read, and is replaced, not written through
        let target = home.join("planted");
        std::fs::write(&target, "match\n").unwrap();
        std::os::unix::fs::symlink(&target, dir(&home).join("engine-e7")).unwrap();
        assert_eq!(for_engine(&home, "e7", &b), None);
        assert_eq!(rec("e7").as_deref(), Some("mismatch\n"));
        assert!(!dir(&home).join("engine-e7").is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "match\n");
        // an oversized record is cut, so never "match"
        std::fs::write(dir(&home).join("engine-e8"), "match\n".repeat(100)).unwrap();
        assert_eq!(for_engine(&home, "e8", &a), None);
        let left: Vec<_> = std::fs::read_dir(dir(&home))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(left.is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn native_on_this_mac() {
        // MTLCopyAllDevices creates Metal device clients: under the gpu-tests lock only
        vmmate_gpulock::gpu_test_guard!();
        let Some(id) = native() else {
            return;
        };
        assert_eq!(id.vendor, 0x106b);
        assert_eq!(id.device & 0xff00, 0x0200);
        assert_eq!(&id.uuid[..8], &uuid(id.vendor, id.device, 0)[..8]);
        assert!(id.memory > 0);
    }
}
