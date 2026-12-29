// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! VMMate's VFS, phase 1 (patch 0037; hotspot census docs/perf/hotspots.md row 2): the
//! in-process pieces of Wine's file layer that cut system calls without changing a single
//! answer.
//!
//! - [`DirCache`]: directory listings (the names `NtQueryDirectoryFile` builds from `readdir`:
//!   unix name, Windows long name, generated 8.3 short name) kept per directory and reused while
//!   the directory is unchanged. "Unchanged" is the directory's `stat` identity: device, inode,
//!   modification and status-change times (nanoseconds on APFS/HFS+), size (APFS: one slot per
//!   entry) and link count. Every create, delete and rename in a directory moves its times, so a
//!   listing is reused only when a fresh `fstat` of the directory (one call, which Wine makes
//!   anyway) still matches the one taken before the listing was read. A listing whose directory
//!   changed less than [`RACY_NS`] before it was read is not kept ("racy", as git's index): a
//!   change in the same clock tick would not move the times. VSCodium lists each of its ~90
//!   built-in extension directories ~11 times during its start.
//! - [`xattr_scan`]: one `listxattr` answers both of Wine's attribute probes (reparse data and
//!   DOS attributes) instead of one `listxattr` each, and [`noxattr_known`] none at all for a
//!   file seen without either in the same state (device, inode, ctime: APFS and HFS+ move ctime
//!   on every xattr change).
//!
//! Callers (ntdll's `file.c`) hold Wine's `dir_mutex` around every cache call; the cache also
//! has its own lock. Listings are malloc'd blobs (this module, unlike the rest of the crate,
//! allocates: it is never called from a signal handler). Rust destination of the whole: the
//! native file service with a shared, FSEvents-maintained index (phase 2).

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

/// A listing read within this long after its directory's last change is not kept.
pub const RACY_NS: u64 = 20_000_000;
/// Directories kept (least recently used is dropped).
pub const SLOTS: usize = 128;
/// Largest listing kept, in entries ("." and ".." included).
pub const MAX_ENTRIES: u32 = 8192;
/// All listings together, in bytes.
pub const MAX_TOTAL_BYTES: usize = 32 << 20;

/// One entry as ntdll's `struct dir_data_names` holds it: NUL-terminated strings.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Name {
    pub long_name: *const u16,
    pub short_name: *const u16,
    pub unix_name: *const u8,
}

/// The directory's identity and state when its listing was read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    pub mtime_ns: u64,
    pub ctime_ns: u64,
    pub size: u64,
    pub nlink: u64,
}

#[derive(Clone, Copy)]
struct Slot {
    dev: u64,
    ino: u64,
    stamp: Stamp,
    used_at: u64,
    blob: *mut u8,
    bytes: usize,
    count: u32,
}

const EMPTY: Slot = Slot {
    dev: 0,
    ino: 0,
    stamp: Stamp {
        mtime_ns: 0,
        ctime_ns: 0,
        size: 0,
        nlink: 0,
    },
    used_at: 0,
    blob: ptr::null_mut(),
    bytes: 0,
    count: 0,
};

pub struct DirCache {
    lock: AtomicBool,
    inner: UnsafeCell<Inner>,
}

struct Inner {
    slots: [Slot; SLOTS],
    tick: u64,
    total: usize,
    hits: u64,
    misses: u64,
    stored: u64,
    racy: u64,
}

// SAFETY: `inner` is only touched while `lock` is held.
unsafe impl Sync for DirCache {}

static CACHE: DirCache = DirCache {
    lock: AtomicBool::new(false),
    inner: UnsafeCell::new(Inner {
        slots: [EMPTY; SLOTS],
        tick: 0,
        total: 0,
        hits: 0,
        misses: 0,
        stored: 0,
        racy: 0,
    }),
};

fn with<R>(f: impl FnOnce(&mut Inner) -> R) -> R {
    while CACHE
        .lock
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: the lock is held, so this is the only reference.
    let r = f(unsafe { &mut *CACHE.inner.get() });
    CACHE.lock.store(false, Ordering::Release);
    r
}

fn free_slot(inner: &mut Inner, i: usize) {
    let s = &mut inner.slots[i];
    if !s.blob.is_null() {
        // SAFETY: blobs come from libc::malloc in `put` and are freed once.
        unsafe { libc::free(s.blob.cast()) };
        inner.total -= s.bytes;
    }
    *s = EMPTY;
}

/// Is `stamp` (taken before reading at `now_ns`) old enough for its listing to be kept?
pub fn settled(stamp: &Stamp, now_ns: u64) -> bool {
    let newest = stamp.mtime_ns.max(stamp.ctime_ns);
    newest != 0 && now_ns >= newest && now_ns - newest >= RACY_NS
}

/// The listing kept for directory (dev, ino) in state `stamp`, as (entries, count).
/// The entries stay valid until the next `put` or `clear` (callers hold Wine's `dir_mutex`).
pub fn get(dev: u64, ino: u64, stamp: &Stamp) -> Option<(*const Name, u32)> {
    with(|inner| {
        inner.tick += 1;
        let tick = inner.tick;
        for i in 0..SLOTS {
            let s = inner.slots[i];
            if !s.blob.is_null() && s.dev == dev && s.ino == ino {
                if s.stamp == *stamp {
                    inner.slots[i].used_at = tick;
                    inner.hits += 1;
                    return Some((s.blob as *const Name, s.count));
                }
                free_slot(inner, i); // the directory changed: this listing is dead
                break;
            }
        }
        inner.misses += 1;
        None
    })
}

/// Bytes of a NUL-terminated string of `T` including the terminator.
///
/// # Safety
/// `p` must point to a NUL-terminated string.
unsafe fn units<T: Copy + PartialEq + Default>(p: *const T) -> usize {
    let mut n = 0;
    // SAFETY: the caller guarantees termination.
    while unsafe { *p.add(n) } != T::default() {
        n += 1;
    }
    n + 1
}

/// Keep a listing read at `now_ns` for directory (dev, ino) in state `stamp` (taken before
/// reading). Returns false when it is not kept (racy, too big, no memory).
///
/// # Safety
/// `names` must hold `count` entries with valid NUL-terminated strings.
pub unsafe fn put(
    dev: u64,
    ino: u64,
    stamp: &Stamp,
    now_ns: u64,
    names: *const Name,
    count: u32,
) -> bool {
    if !settled(stamp, now_ns) {
        with(|inner| inner.racy += 1);
        return false;
    }
    if count == 0 || count > MAX_ENTRIES || names.is_null() {
        return false;
    }
    // layout: [Name; count] then the strings (u16 data first, so it stays aligned)
    let head = count as usize * core::mem::size_of::<Name>();
    let mut wide = 0usize;
    let mut narrow = 0usize;
    for i in 0..count as usize {
        // SAFETY: the caller guarantees `count` valid entries.
        let n = unsafe { *names.add(i) };
        if n.long_name.is_null() || n.short_name.is_null() || n.unix_name.is_null() {
            return false;
        }
        // SAFETY: valid NUL-terminated strings (caller).
        unsafe {
            wide += units(n.long_name) + units(n.short_name);
            narrow += units(n.unix_name);
        }
    }
    let bytes = head + wide * 2 + narrow;
    if bytes > MAX_TOTAL_BYTES / 4 {
        return false;
    }
    // SAFETY: plain allocation; checked for null below.
    let blob = unsafe { libc::malloc(bytes) } as *mut u8;
    if blob.is_null() {
        return false;
    }
    // SAFETY: `blob` has `bytes` bytes; every copy below stays inside it (sizes computed above).
    unsafe {
        let out = blob as *mut Name;
        let mut w = blob.add(head) as *mut u16;
        let mut a = blob.add(head + wide * 2);
        for i in 0..count as usize {
            let n = *names.add(i);
            let ll = units(n.long_name);
            ptr::copy_nonoverlapping(n.long_name, w, ll);
            let long_name = w as *const u16;
            w = w.add(ll);
            let sl = units(n.short_name);
            ptr::copy_nonoverlapping(n.short_name, w, sl);
            let short_name = w as *const u16;
            w = w.add(sl);
            let ul = units(n.unix_name);
            ptr::copy_nonoverlapping(n.unix_name, a, ul);
            let unix_name = a as *const u8;
            a = a.add(ul);
            out.add(i).write(Name {
                long_name,
                short_name,
                unix_name,
            });
        }
    }
    with(|inner| {
        inner.tick += 1;
        let tick = inner.tick;
        // replace this directory's slot, else a free one, else the least recently used
        let mut idx = None;
        for i in 0..SLOTS {
            let s = &inner.slots[i];
            if !s.blob.is_null() && s.dev == dev && s.ino == ino {
                idx = Some(i);
                break;
            }
        }
        let i = idx
            .or_else(|| inner.slots.iter().position(|s| s.blob.is_null()))
            .unwrap_or_else(|| lru(inner));
        free_slot(inner, i);
        while inner.total + bytes > MAX_TOTAL_BYTES {
            let j = lru(inner);
            if inner.slots[j].blob.is_null() {
                break;
            }
            free_slot(inner, j);
        }
        inner.slots[i] = Slot {
            dev,
            ino,
            stamp: *stamp,
            used_at: tick,
            blob,
            bytes,
            count,
        };
        inner.total += bytes;
        inner.stored += 1;
    });
    true
}

fn lru(inner: &Inner) -> usize {
    let mut best = 0;
    for (i, s) in inner.slots.iter().enumerate() {
        if s.blob.is_null() {
            return i;
        }
        if s.used_at < inner.slots[best].used_at {
            best = i;
        }
    }
    best
}

/// Drop every listing.
pub fn clear() {
    with(|inner| {
        for i in 0..SLOTS {
            free_slot(inner, i);
        }
    })
}

/// (hits, misses, stored, racy) since the process started.
pub fn stats() -> [u64; 4] {
    with(|inner| [inner.hits, inner.misses, inner.stored, inner.racy])
}

/// Which of `a` and `b` a `listxattr` name list (`len` bytes of NUL-separated names) holds:
/// bit 0 for `a`, bit 1 for `b`. Exactly Wine's `xattr_exists` test for each name.
pub fn xattr_scan(list: &[u8], a: &[u8], b: &[u8]) -> u32 {
    let mut found = 0;
    let mut i = 0;
    while i < list.len() {
        let end = list[i..]
            .iter()
            .position(|&c| c == 0)
            .map_or(list.len(), |p| i + p);
        let name = &list[i..end];
        if name == a {
            found |= 1;
        }
        if name == b {
            found |= 2;
        }
        i = end + 1;
    }
    found
}

/// Files known to carry neither of Wine's extended attributes, by (device, inode) with the
/// status-change time they had then: on APFS and HFS+ every xattr set or removal moves ctime
/// (checked), so a matching ctime from the `lstat` Wine makes anyway answers without a
/// `listxattr`. Only "absent" is kept; fixed table, no allocation, last writer wins.
const NOX_SLOTS: usize = 8192;

#[derive(Clone, Copy)]
struct Nox {
    dev: u64,
    ino: u64,
    ctime_ns: u64,
}

struct NoxTable {
    lock: AtomicBool,
    slots: UnsafeCell<[Nox; NOX_SLOTS]>,
}

// SAFETY: `slots` is only touched while `lock` is held.
unsafe impl Sync for NoxTable {}

static NOX: NoxTable = NoxTable {
    lock: AtomicBool::new(false),
    slots: UnsafeCell::new(
        [Nox {
            dev: 0,
            ino: 0,
            ctime_ns: 0,
        }; NOX_SLOTS],
    ),
};

fn nox_with<R>(f: impl FnOnce(&mut [Nox; NOX_SLOTS]) -> R) -> R {
    while NOX
        .lock
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: the lock is held, so this is the only reference.
    let r = f(unsafe { &mut *NOX.slots.get() });
    NOX.lock.store(false, Ordering::Release);
    r
}

fn nox_slot(dev: u64, ino: u64) -> usize {
    let h = (ino ^ dev.rotate_left(29)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> 51) as usize % NOX_SLOTS
}

/// Was this file, in this state, seen without either attribute?
pub fn noxattr_known(dev: u64, ino: u64, ctime_ns: u64) -> bool {
    if ctime_ns == 0 {
        return false;
    }
    nox_with(|t| {
        let s = t[nox_slot(dev, ino)];
        s.dev == dev && s.ino == ino && s.ctime_ns == ctime_ns
    })
}

/// Remember that this file, in this state, has neither attribute (not when its last change is
/// within [`RACY_NS`] of `now_ns`: a change in the same clock tick would not move ctime).
pub fn noxattr_put(dev: u64, ino: u64, ctime_ns: u64, now_ns: u64) -> bool {
    if ctime_ns == 0 || now_ns < ctime_ns || now_ns - ctime_ns < RACY_NS {
        return false;
    }
    nox_with(|t| t[nox_slot(dev, ino)] = Nox { dev, ino, ctime_ns });
    true
}

/// Forget a file (its attributes are about to change in this process).
pub fn noxattr_forget(dev: u64, ino: u64) {
    nox_with(|t| {
        let s = &mut t[nox_slot(dev, ino)];
        if s.dev == dev && s.ino == ino {
            *s = Nox {
                dev: 0,
                ino: 0,
                ctime_ns: 0,
            };
        }
    })
}

/// `vmm_vfs_noxattr_known(dev, ino, ctime_ns)`: 1 if the file in this state has neither attribute.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vfs_noxattr_known(dev: u64, ino: u64, ctime_ns: u64) -> i32 {
    noxattr_known(dev, ino, ctime_ns) as i32
}

/// `vmm_vfs_noxattr_put(dev, ino, ctime_ns, now_ns)`: 1 if remembered.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vfs_noxattr_put(dev: u64, ino: u64, ctime_ns: u64, now_ns: u64) -> i32 {
    noxattr_put(dev, ino, ctime_ns, now_ns) as i32
}

/// `vmm_vfs_noxattr_forget(dev, ino)`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vfs_noxattr_forget(dev: u64, ino: u64) {
    noxattr_forget(dev, ino)
}

/// Index of the longest root in `roots` that is `path` itself or a directory above it (whole
/// components: "/a/b" is above "/a/b/c", not above "/a/bc"); `None` entries are skipped.
pub fn longest_root(path: &[u8], roots: &[Option<&[u8]>]) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (i, r) in roots.iter().enumerate() {
        let Some(r) = r else { continue };
        // "/" is above every absolute path; otherwise a trailing slash is not part of the root
        let r = if r.len() > 1 && r.ends_with(b"/") {
            &r[..r.len() - 1]
        } else {
            r
        };
        if r.is_empty() || !path.starts_with(r) {
            continue;
        }
        let rest = &path[r.len()..];
        if !(rest.is_empty() || rest[0] == b'/' || r == b"/") {
            continue;
        }
        if best.is_none_or(|(_, len)| r.len() > len) {
            best = Some((i, r.len()));
        }
    }
    best.map(|(i, _)| i)
}

/// `vmm_vfs_longest_root(path, roots, count)`: index of the longest of `count` roots (NULL =
/// skipped) that is `path` or a directory above it, -1 if none.
///
/// # Safety
/// `path` and every non-NULL root must be NUL-terminated; `roots` must hold `count` pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_longest_root(
    path: *const libc::c_char,
    roots: *const *const libc::c_char,
    count: u32,
) -> i32 {
    const MAX: usize = 32;
    if path.is_null() || roots.is_null() || count as usize > MAX {
        return -1;
    }
    let mut v: [Option<&[u8]>; MAX] = [None; MAX];
    // SAFETY: caller guarantees the pointers and terminators.
    unsafe {
        for (i, slot) in v.iter_mut().enumerate().take(count as usize) {
            let r = *roots.add(i);
            if !r.is_null() {
                *slot = Some(core::slice::from_raw_parts(
                    r as *const u8,
                    units(r as *const u8) - 1,
                ));
            }
        }
        let p = core::slice::from_raw_parts(path as *const u8, units(path as *const u8) - 1);
        longest_root(p, &v[..count as usize]).map_or(-1, |i| i as i32)
    }
}

fn stamp_from(p: *const u64) -> Stamp {
    // SAFETY: callers pass 4 values (header contract).
    unsafe {
        Stamp {
            mtime_ns: *p,
            ctime_ns: *p.add(1),
            size: *p.add(2),
            nlink: *p.add(3),
        }
    }
}

/// `vmm_vfs_dir_get(dev, ino, stamp[4], &names)`: entry count of the listing kept for this
/// directory state (0 = none; `*names` then untouched).
///
/// # Safety
/// `stamp` must point to 4 values, `out` to a writable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_dir_get(
    dev: u64,
    ino: u64,
    stamp: *const u64,
    out: *mut *mut c_void,
) -> u32 {
    if stamp.is_null() || out.is_null() {
        return 0;
    }
    match get(dev, ino, &stamp_from(stamp)) {
        Some((names, count)) => {
            // SAFETY: `out` is writable (caller).
            unsafe { *out = names as *mut c_void };
            count
        }
        None => 0,
    }
}

/// `vmm_vfs_dir_put(dev, ino, stamp[4], now_ns, names, count)`: 1 if the listing was kept.
///
/// # Safety
/// `stamp` must point to 4 values; `names` to `count` `struct vmm_vfs_name` with valid strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_dir_put(
    dev: u64,
    ino: u64,
    stamp: *const u64,
    now_ns: u64,
    names: *const c_void,
    count: u32,
) -> i32 {
    if stamp.is_null() {
        return 0;
    }
    // SAFETY: forwarded caller guarantees.
    unsafe {
        put(
            dev,
            ino,
            &stamp_from(stamp),
            now_ns,
            names as *const Name,
            count,
        ) as i32
    }
}

/// `vmm_vfs_dir_clear()`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vfs_dir_clear() {
    clear();
}

/// `vmm_vfs_dir_stats(out[4])`: hits, misses, stored, racy.
///
/// # Safety
/// `out` must have room for 4 values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_dir_stats(out: *mut i64) {
    if out.is_null() {
        return;
    }
    let s = stats();
    for (i, v) in s.iter().enumerate() {
        // SAFETY: 4 slots (caller).
        unsafe { *out.add(i) = *v as i64 };
    }
}

/// `vmm_vfs_xattr_scan(list, len, a, b)`: bit 0 if `a` is in the name list, bit 1 if `b` is.
///
/// # Safety
/// `list` must be valid for `len` bytes; `a` and `b` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_xattr_scan(
    list: *const u8,
    len: i64,
    a: *const libc::c_char,
    b: *const libc::c_char,
) -> u32 {
    if list.is_null() || len <= 0 || a.is_null() || b.is_null() {
        return 0;
    }
    // SAFETY: caller guarantees the lengths and terminators.
    unsafe {
        let list = core::slice::from_raw_parts(list, len as usize);
        let a = core::slice::from_raw_parts(a as *const u8, units(a as *const u8) - 1);
        let b = core::slice::from_raw_parts(b as *const u8, units(b as *const u8) - 1);
        xattr_scan(list, a, b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(core::iter::once(0)).collect()
    }

    fn st(m: u64) -> Stamp {
        Stamp {
            mtime_ns: m,
            ctime_ns: m,
            size: 96,
            nlink: 3,
        }
    }

    #[test]
    fn xattr_names() {
        let list = b"com.apple.quarantine\0user.DOSATTRIB\0user.WINEREPARSE\0";
        assert_eq!(xattr_scan(list, b"user.WINEREPARSE", b"user.DOSATTRIB"), 3);
        assert_eq!(
            xattr_scan(b"user.DOSATTRIB\0", b"user.WINEREPARSE", b"user.DOSATTRIB"),
            2
        );
        assert_eq!(
            xattr_scan(b"user.DOSATTRIBX\0user.DOS\0", b"x", b"user.DOSATTRIB"),
            0,
            "exact names only"
        );
        assert_eq!(xattr_scan(b"", b"a", b"b"), 0);
        assert_eq!(xattr_scan(b"a", b"a", b"b"), 1, "unterminated last name");
    }

    #[test]
    fn noxattr() {
        let t = 5_000_000_000u64;
        assert!(!noxattr_known(1, 42, t));
        assert!(
            !noxattr_put(1, 42, t, t + RACY_NS - 1),
            "racy: changed just before"
        );
        assert!(!noxattr_put(1, 42, 0, t), "no ctime");
        assert!(noxattr_put(1, 42, t, t + RACY_NS));
        assert!(noxattr_known(1, 42, t));
        assert!(
            !noxattr_known(1, 42, t + 1),
            "ctime moved (an xattr was set)"
        );
        assert!(!noxattr_known(2, 42, t), "other device");
        assert!(!noxattr_known(1, 42, 0));
        noxattr_forget(1, 42);
        assert!(!noxattr_known(1, 42, t));
        noxattr_forget(1, 43); // absent: no effect
    }

    #[test]
    fn roots() {
        let c: &[u8] = b"/Users/o/p/drive_c";
        let d: &[u8] = b"/Users/o/p/drive_c/sub";
        let z: &[u8] = b"/";
        let roots = [Some(c), None, Some(d), Some(z)];
        assert_eq!(
            longest_root(b"/Users/o/p/drive_c/windows/x.dll", &roots),
            Some(0)
        );
        assert_eq!(
            longest_root(b"/Users/o/p/drive_c", &roots),
            Some(0),
            "the root itself"
        );
        assert_eq!(
            longest_root(b"/Users/o/p/drive_c/sub/f", &roots),
            Some(2),
            "deepest wins"
        );
        assert_eq!(
            longest_root(b"/Users/o/p/drive_c/subway", &roots),
            Some(0),
            "whole components only"
        );
        assert_eq!(
            longest_root(b"/Users/o/p/drive_cx/f", &roots),
            Some(3),
            "only / is above it"
        );
        assert_eq!(
            longest_root(b"/Users/o/p/drive_cx/f", &[Some(c), None]),
            None
        );
        assert_eq!(
            longest_root(
                b"/Users/o/p/drive_c/f",
                &[Some(b"/Users/o/p/drive_c/".as_slice())]
            ),
            Some(0)
        );
        assert_eq!(longest_root(b"relative", &[Some(z)]), None);
        assert_eq!(longest_root(b"/a", &[Some(b"".as_slice())]), None);
    }

    // One test for the cache: it is a process-wide static.
    #[test]
    fn dir_cache() {
        clear();
        let longs: Vec<Vec<u16>> = [".", "..", "Foo.txt", "a long name.text"]
            .iter()
            .map(|s| w(s))
            .collect();
        let shorts: Vec<Vec<u16>> = ["", "", "", "ALONGN~1.TEX"].iter().map(|s| w(s)).collect();
        let unixes: Vec<Vec<u8>> = [".", "..", "Foo.txt", "a long name.text"]
            .iter()
            .map(|s| s.bytes().chain(core::iter::once(0)).collect())
            .collect();
        let names: Vec<Name> = (0..4)
            .map(|i| Name {
                long_name: longs[i].as_ptr(),
                short_name: shorts[i].as_ptr(),
                unix_name: unixes[i].as_ptr(),
            })
            .collect();
        let s = st(1_000_000_000);
        assert!(get(1, 2, &s).is_none());
        // racy: read within RACY_NS of the last change
        // SAFETY: `names` holds 4 entries whose strings (from `w` and `unixes`) are NUL-terminated and alive.
        assert!(!unsafe { put(1, 2, &s, 1_000_000_000 + RACY_NS - 1, names.as_ptr(), 4) });
        assert!(get(1, 2, &s).is_none());
        // clock behind the directory's times: not kept either
        // SAFETY: `names` holds 4 entries whose strings are NUL-terminated and alive.
        assert!(!unsafe { put(1, 2, &s, 999, names.as_ptr(), 4) });
        // SAFETY: `names` holds 4 entries whose strings are NUL-terminated and alive.
        assert!(unsafe { put(1, 2, &s, 1_000_000_000 + RACY_NS, names.as_ptr(), 4) });
        let (p, n) = get(1, 2, &s).expect("hit");
        assert_eq!(n, 4);
        // SAFETY: `get` returned n = 4 entries at `p`, valid until the next put/clear (this test is the cache's only user).
        let e = unsafe { *p.add(3) };
        assert_eq!(
            // SAFETY: `e` points into the cache's own NUL-terminated copy, at least longs[3].len() units long.
            unsafe { core::slice::from_raw_parts(e.long_name, longs[3].len()) },
            &longs[3][..]
        );
        assert_eq!(
            // SAFETY: `e` points into the cache's own NUL-terminated copy, at least shorts[3].len() units long.
            unsafe { core::slice::from_raw_parts(e.short_name, shorts[3].len()) },
            &shorts[3][..]
        );
        assert_eq!(
            // SAFETY: `e` points into the cache's own NUL-terminated copy, at least unixes[3].len() bytes long.
            unsafe { core::slice::from_raw_parts(e.unix_name, unixes[3].len()) },
            &unixes[3][..]
        );
        // same inode on another device, or any field of the state different: miss
        assert!(get(9, 2, &s).is_none());
        let mut s2 = s;
        s2.size += 32;
        assert!(get(1, 2, &s2).is_none(), "a changed directory misses");
        assert!(
            get(1, 2, &s).is_none(),
            "... and its old listing is dropped"
        );
        // nlink and ctime are part of the state too
        // SAFETY: `names` holds 4 entries whose strings are NUL-terminated and alive.
        assert!(unsafe { put(1, 2, &s, 2_000_000_000, names.as_ptr(), 4) });
        let mut s3 = s;
        s3.nlink += 1;
        assert!(get(1, 2, &s3).is_none());
        // SAFETY: `names` holds 4 entries whose strings are NUL-terminated and alive.
        assert!(unsafe { put(1, 2, &s, 2_000_000_000, names.as_ptr(), 4) });
        let mut s4 = s;
        s4.ctime_ns += 1;
        assert!(get(1, 2, &s4).is_none());
        // LRU eviction: fill every slot, the least recently used goes
        for k in 0..SLOTS as u64 {
            // SAFETY: `names` holds 4 entries whose strings are NUL-terminated and alive.
            assert!(unsafe { put(100 + k, 1, &s, 2_000_000_000, names.as_ptr(), 4) });
        }
        assert!(get(100, 1, &s).is_some(), "touch 100");
        // SAFETY: `names` holds 4 entries whose strings are NUL-terminated and alive.
        assert!(unsafe { put(999, 1, &s, 2_000_000_000, names.as_ptr(), 4) });
        assert!(get(100, 1, &s).is_some(), "recently used survives");
        assert!(get(101, 1, &s).is_none(), "least recently used evicted");
        // empty or oversized listings are not kept
        // SAFETY: a count of 0 is refused before `names` is read.
        assert!(!unsafe { put(5, 5, &s, 2_000_000_000, names.as_ptr(), 0) });
        // SAFETY: a count above MAX_ENTRIES is refused before `names` is read, so the 4-entry array is never overrun.
        assert!(!unsafe { put(5, 5, &s, 2_000_000_000, names.as_ptr(), MAX_ENTRIES + 1) });
        let [hits, misses, stored, racy] = stats();
        assert!(hits >= 3 && misses >= 5 && stored >= SLOTS as u64 && racy >= 2);
        clear();
        assert!(get(100, 1, &s).is_none());
        with(|inner| assert_eq!(inner.total, 0, "every blob freed"));
    }
}
