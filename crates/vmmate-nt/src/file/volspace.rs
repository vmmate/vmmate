// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Free space of an APFS volume as macOS reports it to users (engine patch 0241).
//!
//! Wine's `get_full_size_info` (FileFsSizeInformation, FileFsFullSizeInformation(Ex), so
//! GetDiskFreeSpace(Ex), GetDiskSpaceInformation and mountmgr) answers with `statvfs`'s
//! `f_bavail`. On APFS that leaves out *purgeable* space (caches, local snapshots, iCloud
//! files that can be evicted), which macOS frees on demand and Finder counts as available:
//! Steam saw "not enough storage" with 120 GB free in Finder. macOS's own number for
//! user-initiated writes is `NSURLVolumeAvailableCapacityForImportantUsageKey`
//! (CoreFoundation `kCFURLVolumeAvailableCapacityForImportantUsageKey`): free plus purgeable.
//!
//! [`vmm_nt_volume_purgeable`] returns that key's value less `f_bavail`, the purgeable bytes
//! ntdll adds to both available counts. Rules:
//! - only local APFS volumes not under `/Volumes/` (the system and data volumes): the query
//!   goes to the volume's mount point, never to the app's path, so it cannot raise a TCC
//!   prompt (removable and network volumes are TCC-protected; they keep `f_bavail`);
//! - the query costs ~16 ms (CacheDelete over XPC), so its result is cached per volume for
//!   [`TTL_SECS`]; `f_bavail` itself is read fresh on every call, so a write shows at once;
//! - any failure (no CoreFoundation, the key missing, a smaller answer) adds nothing;
//! - `VMMATE_NT_PURGEABLE=0` turns it off.
//!
//! Not signal safe (CoreFoundation, XPC): its only caller is NtQueryVolumeInformationFile.
//! CoreFoundation is resolved at run time, as in `cpus` (the wineserver links this staticlib
//! without the framework).

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// How long a volume's purgeable size is reused.
pub const TTL_SECS: u64 = 30;

const SLOTS: usize = 4;

/// Per volume: `key << 32 | purgeable MiB` (key: a non-zero hash of the fsid) and the
/// monotonic second it was taken. A torn pair only costs an early or late refresh.
static CACHE: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static STAMP: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// 0 unknown, 1 on, 2 off.
static SWITCH: AtomicU8 = AtomicU8::new(0);

/// Whether a volume gets the purgeable space: local APFS, not mounted under `/Volumes/`.
pub fn eligible(fstype: &[u8], local: bool, mount: &[u8]) -> bool {
    fstype == b"apfs" && local && !mount.starts_with(b"/Volumes/") && mount.first() == Some(&b'/')
}

/// The cache key of a volume: never 0 (an empty slot).
pub fn key(fsid: [i32; 2]) -> u32 {
    let v = (fsid[0] as u32 as u64) << 32 | fsid[1] as u32 as u64;
    let h = (v.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as u32;
    h.max(1)
}

/// The purgeable bytes from macOS's "important usage" answer and `f_bavail` in bytes.
pub fn purgeable(important: i64, avail: u64) -> u64 {
    u64::try_from(important).map_or(0, |i| i.saturating_sub(avail))
}

/// The cached purgeable bytes of volume `k` at second `now`, or None (refresh).
pub fn cached(k: u32, now: u64) -> Option<u64> {
    let slot = k as usize % SLOTS;
    let v = CACHE[slot].load(Ordering::Acquire);
    let at = STAMP[slot].load(Ordering::Acquire);
    ((v >> 32) as u32 == k && now.wrapping_sub(at) < TTL_SECS).then_some((v & 0xffff_ffff) << 20)
}

pub fn store(k: u32, now: u64, bytes: u64) {
    let slot = k as usize % SLOTS;
    let mib = (bytes >> 20).min(0xffff_ffff);
    STAMP[slot].store(now, Ordering::Release);
    CACHE[slot].store((k as u64) << 32 | mib, Ordering::Release);
}

fn switched_on() -> bool {
    match SWITCH.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            // SAFETY: NUL-terminated name; the result is NULL or a NUL-terminated string.
            let p = unsafe { libc::getenv(c"VMMATE_NT_PURGEABLE".as_ptr()) };
            // SAFETY: checked non-null, NUL-terminated (getenv).
            let off = !p.is_null() && unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes() == b"0";
            SWITCH.store(if off { 2 } else { 1 }, Ordering::Relaxed);
            !off
        }
    }
}

#[cfg(target_os = "macos")]
fn now_secs() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64
}

#[cfg(target_os = "macos")]
fn c_bytes(s: &[libc::c_char]) -> &[u8] {
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    // SAFETY: c_char and u8 have the same size and alignment; `n` is within `s`.
    unsafe { core::slice::from_raw_parts(s.as_ptr().cast(), n) }
}

/// Purgeable bytes of the volume holding `fd` (0: none, not eligible, or unknown).
///
/// # Safety
/// `fd` is any descriptor (an invalid one gives 0). Not from a signal handler.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_volume_purgeable(fd: i32) -> u64 {
    if !switched_on() {
        return 0;
    }
    volume_purgeable(fd)
}

#[cfg(not(target_os = "macos"))]
fn volume_purgeable(_fd: i32) -> u64 {
    0
}

#[cfg(target_os = "macos")]
fn volume_purgeable(fd: i32) -> u64 {
    // SAFETY: an all-zero statfs is a valid out buffer.
    let mut st: libc::statfs = unsafe { core::mem::zeroed() };
    // SAFETY: fstatfs into a local; any fd value is allowed (EBADF).
    if unsafe { libc::fstatfs(fd, &mut st) } != 0 {
        return 0;
    }
    let local = st.f_flags & libc::MNT_LOCAL as u32 != 0;
    if !eligible(c_bytes(&st.f_fstypename), local, c_bytes(&st.f_mntonname)) {
        return 0;
    }
    // SAFETY: fsid_t is two i32s.
    let fsid: [i32; 2] = unsafe { core::mem::transmute(st.f_fsid) };
    let k = key(fsid);
    let now = now_secs();
    if let Some(p) = cached(k, now) {
        return p;
    }
    let avail = st.f_bavail.saturating_mul(st.f_bsize as u64);
    let p = cf::important_usage(&st.f_mntonname).map_or(0, |i| purgeable(i, avail));
    store(k, now, p);
    p & !((1 << 20) - 1)
}

#[cfg(target_os = "macos")]
mod cf {
    use core::ffi::{c_char, c_void};
    use core::sync::atomic::{AtomicU8, Ordering};

    type CFTypeRef = *const c_void;

    type UrlFromPath = unsafe extern "C" fn(CFTypeRef, *const u8, isize, u8) -> CFTypeRef;
    type CopyProperty =
        unsafe extern "C" fn(CFTypeRef, CFTypeRef, *mut CFTypeRef, *mut CFTypeRef) -> u8;
    type NumberValue = unsafe extern "C" fn(CFTypeRef, isize, *mut c_void) -> u8;
    type TypeId = unsafe extern "C" fn() -> usize;
    type TypeOf = unsafe extern "C" fn(CFTypeRef) -> usize;
    type Release = unsafe extern "C" fn(CFTypeRef);
    type PoolPush = unsafe extern "C" fn() -> *mut c_void;
    type PoolPop = unsafe extern "C" fn(*mut c_void);

    #[derive(Clone, Copy)]
    pub(super) struct Api {
        url_from_path: UrlFromPath,
        copy_property: CopyProperty,
        number_value: NumberValue,
        number_type: TypeId,
        type_of: TypeOf,
        release: Release,
        pub(super) key: CFTypeRef,
        pool_push: Option<PoolPush>,
        pool_pop: Option<PoolPop>,
    }

    fn sym(h: *mut c_void, name: &core::ffi::CStr) -> Option<*mut c_void> {
        // SAFETY: a valid handle (or RTLD_DEFAULT) and a NUL-terminated name.
        let p = unsafe { libc::dlsym(h, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    }

    /// The resolved API, written once by the first thread to finish resolving it (state 0
    /// empty, 1 being written, 2 ready). Wait-free: a thread that finds it not ready resolves
    /// for itself (dlopen of the loaded framework and dlsym are cheap and give the same values).
    struct Slot(core::cell::UnsafeCell<core::mem::MaybeUninit<Option<Api>>>);
    // SAFETY: written once under STATE 0 -> 1, read only after STATE 2 (Release/Acquire).
    unsafe impl Sync for Slot {}
    static SLOT: Slot = Slot(core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()));
    static STATE: AtomicU8 = AtomicU8::new(0);

    pub(super) fn load() -> Option<Api> {
        if STATE.load(Ordering::Acquire) == 2 {
            // SAFETY: STATE 2: the slot was fully written before the Release store.
            return unsafe { (*SLOT.0.get()).assume_init() };
        }
        let api = resolve();
        if STATE
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            // SAFETY: only the thread that moved STATE 0 -> 1 writes, and no reader looks
            // before STATE 2.
            unsafe { (*SLOT.0.get()).write(api) };
            STATE.store(2, Ordering::Release);
        }
        api
    }

    fn resolve() -> Option<Api> {
        // SAFETY: the system framework path; the handle stays open (never dlclose'd).
        let h = unsafe {
            libc::dlopen(
                c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            )
        };
        if h.is_null() {
            return None;
        }
        let key = sym(h, c"kCFURLVolumeAvailableCapacityForImportantUsageKey")?;
        let url = sym(h, c"CFURLCreateFromFileSystemRepresentation")?;
        let copy = sym(h, c"CFURLCopyResourcePropertyForKey")?;
        let value = sym(h, c"CFNumberGetValue")?;
        let number = sym(h, c"CFNumberGetTypeID")?;
        let type_of = sym(h, c"CFGetTypeID")?;
        let release = sym(h, c"CFRelease")?;
        let push = sym(libc::RTLD_DEFAULT, c"objc_autoreleasePoolPush");
        let pop = sym(libc::RTLD_DEFAULT, c"objc_autoreleasePoolPop");
        // SAFETY: each transmute: the exported CoreFoundation / objc function has exactly
        // this C signature; `key` is the address of an exported CFStringRef variable.
        unsafe {
            Some(Api {
                url_from_path: core::mem::transmute::<*mut c_void, UrlFromPath>(url),
                copy_property: core::mem::transmute::<*mut c_void, CopyProperty>(copy),
                number_value: core::mem::transmute::<*mut c_void, NumberValue>(value),
                number_type: core::mem::transmute::<*mut c_void, TypeId>(number),
                type_of: core::mem::transmute::<*mut c_void, TypeOf>(type_of),
                release: core::mem::transmute::<*mut c_void, Release>(release),
                key: *(key as *const CFTypeRef),
                pool_push: push.map(|p| core::mem::transmute::<*mut c_void, PoolPush>(p)),
                pool_pop: pop.map(|p| core::mem::transmute::<*mut c_void, PoolPop>(p)),
            })
        }
    }

    const SINT64: isize = 4;

    /// `kCFURLVolumeAvailableCapacityForImportantUsageKey` of the volume mounted at `mount`.
    pub(super) fn important_usage(mount: &[c_char]) -> Option<i64> {
        let len = mount.iter().position(|&c| c == 0)?;
        if len == 0 {
            return None;
        }
        let api = load()?;
        if api.key.is_null() {
            return None;
        }
        // an objc pool: CoreFoundation may autorelease on this (non-Cocoa) thread
        // SAFETY: plain objc runtime calls, push before pop on this thread.
        let pool = api.pool_push.map(|f| unsafe { f() });
        // SAFETY: `mount` holds `len` bytes; CoreFoundation calls on objects we own, each
        // created object released once.
        let r = unsafe {
            let url =
                (api.url_from_path)(core::ptr::null(), mount.as_ptr().cast(), len as isize, 1);
            if url.is_null() {
                None
            } else {
                let mut n: CFTypeRef = core::ptr::null();
                let ok = (api.copy_property)(url, api.key, &mut n, core::ptr::null_mut());
                let mut v = 0i64;
                let got = ok != 0
                    && !n.is_null()
                    && (api.type_of)(n) == (api.number_type)()
                    && (api.number_value)(n, SINT64, (&mut v as *mut i64).cast()) != 0;
                if !n.is_null() {
                    (api.release)(n);
                }
                (api.release)(url);
                got.then_some(v)
            }
        };
        if let (Some(p), Some(pop)) = (pool, api.pool_pop) {
            // SAFETY: the pool pushed above on this thread.
            unsafe { pop(p) };
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligibility() {
        assert!(eligible(b"apfs", true, b"/System/Volumes/Data"));
        assert!(eligible(b"apfs", true, b"/"));
        assert!(!eligible(b"apfs", true, b"/Volumes/External"));
        assert!(!eligible(b"apfs", false, b"/System/Volumes/Data"));
        assert!(!eligible(b"hfs", true, b"/"));
        assert!(!eligible(b"smbfs", false, b"/Volumes/share"));
        assert!(!eligible(b"apfs", true, b""));
    }

    #[test]
    fn purgeable_math() {
        assert_eq!(purgeable(36_600_000_000, 30_300_000_000), 6_300_000_000);
        // macOS answering less than f_bavail, or a negative number: nothing added
        assert_eq!(purgeable(1_000, 2_000), 0);
        assert_eq!(purgeable(-1, 0), 0);
    }

    #[test]
    fn key_never_zero_and_cache_expires() {
        assert_ne!(key([0, 0]), 0);
        let k = key([0x1234, 0x5678]);
        store(k, 1000, 5 << 30);
        assert_eq!(cached(k, 1000), Some(5 << 30));
        assert_eq!(cached(k, 1000 + TTL_SECS - 1), Some(5 << 30));
        assert_eq!(cached(k, 1000 + TTL_SECS), None);
        // another volume in the same slot is a miss, not its neighbour's value
        let other = (1..u32::MAX)
            .map(|i| key([i as i32, 7]))
            .find(|&o| o != k && o as usize % SLOTS == k as usize % SLOTS)
            .unwrap();
        assert_eq!(cached(other, 1000), None);
    }

    /// The live answer on this Mac's data volume (no TCC: the mount point is queried).
    #[cfg(target_os = "macos")]
    #[test]
    fn live_data_volume() {
        let dir =
            std::ffi::CString::new(std::env::temp_dir().into_os_string().into_encoded_bytes())
                .unwrap();
        // SAFETY: open a directory read-only; closed below.
        let fd = unsafe { libc::open(dir.as_ptr(), libc::O_RDONLY) };
        assert!(fd >= 0);
        // SAFETY: a valid fd.
        let p = unsafe { vmm_nt_volume_purgeable(fd) };
        // a second call is served from the cache: same value
        // SAFETY: as above.
        let q = unsafe { vmm_nt_volume_purgeable(fd) };
        // SAFETY: our fd.
        unsafe { libc::close(fd) };
        assert_eq!(p, q);
        assert_eq!(p % (1 << 20), 0);
        eprintln!("purgeable on the data volume: {} MiB", p >> 20);
        // the API is resolved once and then served from the slot
        let a = cf::load().map(|a| a.key);
        assert!(a.is_some());
        assert_eq!(cf::load().map(|a| a.key), a);
        // SAFETY: an invalid descriptor is answered with 0.
        assert_eq!(unsafe { vmm_nt_volume_purgeable(-1) }, 0);
    }
}
