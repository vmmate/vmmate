// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Directory attribute sweeps (OPT-LAUNCH R21; design docs/designs/opt-launch-dirbulk.md):
//! the attributes `NtQueryDirectoryFile` reports for every entry of a directory, read with a few
//! `getattrlistbulk` calls instead of one `lstat` (plus `stat("<sub>/..")` for each subdirectory)
//! per entry.
//!
//! A [`Sweep`] holds, by unix name, what `lstat` would answer for each regular file and plain
//! directory of one directory: device, inode, mode, size, allocation and the four times. Entries
//! whose `lstat` the sweep cannot stand for are left out, so the caller stats them as before:
//! symbolic links and every other non-regular type, mount points and automount triggers (the
//! sweep sees the covered directory, `lstat` the mounted root), firmlinks, compressed or dataless
//! files, files with more than one link, entries on another device and entries the kernel
//! reported an error for.
//!
//! A sweep is a snapshot: ntdll keeps one per directory scan, and only while the directory's
//! state (its `fstat` stamp) and the process's file-change generation are unchanged and the
//! sweep is young (file.c, patch arm64ec/0070).
//! Sweeps are malloc'd; never called from a signal handler.

use core::ffi::{CStr, c_void};
use core::ptr;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use crate::vfs::Stamp;

/// What `lstat` answers for one entry (the fields ntdll's directory listing reads).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct BulkAttr {
    pub dev: u64,
    pub ino: u64,
    /// `S_IFREG` or `S_IFDIR` plus the permission bits.
    pub mode: u32,
    /// 1 (directories: not reported; files with more links are not swept).
    pub nlink: u32,
    /// Files only (0 for directories, which ntdll reports as size 0).
    pub size: u64,
    /// Bytes allocated, files only (`lstat`'s `st_blocks` is this rounded up to 512, / 512).
    pub alloc: u64,
    /// sec, nsec pairs: access, modification, status change, birth.
    pub atime: [i64; 2],
    pub mtime: [i64; 2],
    pub ctime: [i64; 2],
    pub btime: [i64; 2],
}

/// Directories with more entries are not swept (memory bound: ~130 bytes per entry).
pub const MAX_SWEEP_ENTRIES: usize = 32768;

#[derive(Clone, Copy)]
struct Entry {
    attr: BulkAttr,
    name_off: u32,
    name_len: u32,
    hash: u64,
}

/// One directory's sweep: entries, their names and an open-addressing index by name.
pub struct Sweep {
    entries: *mut Entry,
    count: usize,
    names: *mut u8,
    table: *mut u32,
    mask: usize,
}

fn fnv(name: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in name {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

impl Sweep {
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The attributes kept for `name`, if the sweep stands for its `lstat`.
    pub fn find(&self, name: &[u8]) -> Option<BulkAttr> {
        let h = fnv(name);
        let mut i = h as usize & self.mask;
        loop {
            // SAFETY: `table` has mask + 1 slots and `i` is masked; at most half are used, so the
            // probe meets an empty slot.
            let slot = unsafe { *self.table.add(i) };
            if slot == 0 {
                return None;
            }
            // SAFETY: slots hold 1-based indexes of the `count` entries.
            let e = unsafe { *self.entries.add(slot as usize - 1) };
            if e.hash == h && e.name_len as usize == name.len() {
                // SAFETY: every entry's name lies inside `names` (written by `read`).
                let n = unsafe {
                    core::slice::from_raw_parts(self.names.add(e.name_off as usize), name.len())
                };
                if n == name {
                    return Some(e.attr);
                }
            }
            i = (i + 1) & self.mask;
        }
    }
}

impl Drop for Sweep {
    fn drop(&mut self) {
        // SAFETY: the three buffers come from libc::realloc/calloc (or are null) and are owned here.
        unsafe {
            libc::free(self.entries.cast());
            libc::free(self.names.cast());
            libc::free(self.table.cast());
        }
    }
}

/// A malloc'd growable array (no `alloc` crate in this `no_std` library).
struct Grow<T> {
    p: *mut T,
    len: usize,
    cap: usize,
}

impl<T: Copy> Grow<T> {
    const fn new() -> Self {
        Grow {
            p: ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }

    fn reserve(&mut self, more: usize) -> bool {
        if self.len + more <= self.cap {
            return true;
        }
        let cap = (self.cap * 2).max(self.len + more).max(64);
        let Some(bytes) = cap.checked_mul(core::mem::size_of::<T>()) else {
            return false;
        };
        // SAFETY: `p` is null or came from realloc; realloc keeps the old contents.
        let p = unsafe { libc::realloc(self.p.cast(), bytes) } as *mut T;
        if p.is_null() {
            return false;
        }
        self.p = p;
        self.cap = cap;
        true
    }

    fn push(&mut self, v: T) -> bool {
        if !self.reserve(1) {
            return false;
        }
        // SAFETY: room reserved just above.
        unsafe { self.p.add(self.len).write(v) };
        self.len += 1;
        true
    }

    fn take(&mut self) -> *mut T {
        let p = self.p;
        self.p = ptr::null_mut();
        p
    }
}

impl Grow<u8> {
    fn extend(&mut self, s: &[u8]) -> bool {
        if !self.reserve(s.len()) {
            return false;
        }
        // SAFETY: room reserved just above; `s` cannot alias our buffer.
        unsafe { ptr::copy_nonoverlapping(s.as_ptr(), self.p.add(self.len), s.len()) };
        self.len += s.len();
        true
    }
}

impl<T> Drop for Grow<T> {
    fn drop(&mut self) {
        // SAFETY: null or a realloc'd block owned here.
        unsafe { libc::free(self.p.cast()) };
    }
}

/// `sys/attr.h` and `sys/stat.h` values (Darwin ABI; not all are in the libc crate).
mod abi {
    pub const ATTR_BIT_MAP_COUNT: u16 = 5;
    pub const ATTR_CMN_NAME: u32 = 0x0000_0001;
    pub const ATTR_CMN_DEVID: u32 = 0x0000_0002;
    pub const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    pub const ATTR_CMN_CRTIME: u32 = 0x0000_0200;
    pub const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    pub const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
    pub const ATTR_CMN_ACCTIME: u32 = 0x0000_1000;
    pub const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
    pub const ATTR_CMN_FLAGS: u32 = 0x0004_0000;
    pub const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    pub const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    pub const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    pub const ATTR_DIR_MOUNTSTATUS: u32 = 0x0000_0004;
    pub const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
    pub const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
    pub const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
    /// `enum vtype`
    pub const VREG: u32 = 1;
    pub const VDIR: u32 = 2;
    pub const UF_COMPRESSED: u32 = 0x0000_0020;
    pub const SF_FIRMLINK: u32 = 0x0080_0000;
    pub const SF_DATALESS: u32 = 0x4000_0000;
    pub const S_IFREG: u32 = 0o100000;
    pub const S_IFDIR: u32 = 0o040000;

    /// Asked of every entry.
    pub const COMMON: u32 = ATTR_CMN_RETURNED_ATTRS
        | ATTR_CMN_ERROR
        | ATTR_CMN_NAME
        | ATTR_CMN_DEVID
        | ATTR_CMN_OBJTYPE
        | ATTR_CMN_CRTIME
        | ATTR_CMN_MODTIME
        | ATTR_CMN_CHGTIME
        | ATTR_CMN_ACCTIME
        | ATTR_CMN_ACCESSMASK
        | ATTR_CMN_FLAGS
        | ATTR_CMN_FILEID;
    /// Common attributes an entry must come back with (all but the optional error).
    pub const COMMON_NEEDED: u32 = COMMON & !(ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_ERROR);
    pub const DIR: u32 = ATTR_DIR_MOUNTSTATUS;
    pub const FILE: u32 = ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH;
}

/// A bounds-checked reader over one packed entry (4-byte aligned fields, 8-byte values unaligned).
struct Rd<'a> {
    b: &'a [u8],
    at: usize,
}

impl Rd<'_> {
    fn u32(&mut self) -> Option<u32> {
        let v = self.b.get(self.at..self.at.checked_add(4)?)?;
        self.at += 4;
        Some(u32::from_ne_bytes([v[0], v[1], v[2], v[3]]))
    }

    fn u64(&mut self) -> Option<u64> {
        let v = self.b.get(self.at..self.at.checked_add(8)?)?;
        self.at += 8;
        let mut a = [0u8; 8];
        a.copy_from_slice(v);
        Some(u64::from_ne_bytes(a))
    }

    fn ts(&mut self) -> Option<[i64; 2]> {
        Some([self.u64()? as i64, self.u64()? as i64])
    }
}

/// One packed entry (its length word included) as (name, attributes), or `None` when the sweep
/// cannot stand for this entry's `lstat` on device `dir_dev`. Layout (getattrlistbulk(2)): length,
/// returned attribute_set_t, the error word when returned, then the returned attributes in bit
/// order: name reference, devid, objtype, crtime, modtime, chgtime, acctime, accessmask, flags,
/// fileid, then the directory's mount status or the file's link count, alloc size, data length.
pub fn parse_entry(e: &[u8], dir_dev: u64) -> Option<(&[u8], BulkAttr)> {
    use abi::*;
    let mut r = Rd { b: e, at: 4 };
    let common = r.u32()?;
    let _vol = r.u32()?;
    let dir = r.u32()?;
    let file = r.u32()?;
    let _fork = r.u32()?;
    if common & ATTR_CMN_ERROR != 0 && r.u32()? != 0 {
        return None;
    }
    if common & COMMON_NEEDED != COMMON_NEEDED {
        return None;
    }
    let name_at = r.at;
    let off = r.u32()? as i32;
    let len = r.u32()? as usize;
    let start = usize::try_from(name_at as i64 + off as i64).ok()?;
    let name = e.get(start..start.checked_add(len)?)?;
    let name = &name[..name.iter().position(|&c| c == 0)?];
    if name.is_empty() || name == b"." || name == b".." {
        return None;
    }
    let mut a = BulkAttr {
        dev: r.u32()? as i32 as i64 as u64,
        ..BulkAttr::default()
    };
    let objtype = r.u32()?;
    a.btime = r.ts()?;
    a.mtime = r.ts()?;
    a.ctime = r.ts()?;
    a.atime = r.ts()?;
    let access = r.u32()?;
    let flags = r.u32()?;
    a.ino = r.u64()?;
    if a.dev != dir_dev || flags & (UF_COMPRESSED | SF_FIRMLINK | SF_DATALESS) != 0 {
        return None;
    }
    a.nlink = 1;
    match objtype {
        VDIR => {
            if dir & DIR != DIR || r.u32()? != 0 {
                return None; // a mount point or trigger: lstat sees the mounted root
            }
            a.mode = S_IFDIR | (access & 0o7777);
        }
        VREG => {
            if file & FILE != FILE || r.u32()? != 1 {
                return None; // hard links: the sweep's file id is the link's on HFS+
            }
            a.alloc = r.u64()?;
            a.size = r.u64()?;
            a.mode = S_IFREG | (access & 0o7777);
        }
        _ => return None,
    }
    Some((name, a))
}

/// Sweep the directory open at `dirfd` (on device `dir_dev`). `None` when it cannot be swept
/// (too large, no memory, an error from the kernel): the caller stats every entry then.
#[cfg(target_os = "macos")]
pub fn read(dirfd: i32, dir_dev: u64) -> Option<Sweep> {
    const BUF: usize = 128 << 10;
    struct Owned(i32, *mut c_void);
    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the descriptor and buffer are owned by this guard (free(NULL) is a no-op).
            unsafe {
                libc::close(self.0);
                libc::free(self.1);
            }
        }
    }
    let mut list = libc::attrlist {
        bitmapcount: abi::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: abi::COMMON,
        volattr: 0,
        dirattr: abi::DIR,
        fileattr: abi::FILE,
        forkattr: 0,
    };
    // SAFETY: a fresh descriptor of the same directory, so the caller's offset is untouched.
    let fd = unsafe {
        libc::openat(
            dirfd,
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: zeroed allocation (every byte the parser may look at is initialized), checked below.
    let buf = unsafe { libc::calloc(1, BUF) };
    let _owned = Owned(fd, buf);
    if buf.is_null() {
        return None;
    }
    let mut entries: Grow<Entry> = Grow::new();
    let mut names: Grow<u8> = Grow::new();
    loop {
        // SAFETY: `list` and `buf` (BUF bytes) are valid for the call.
        let n = unsafe { libc::getattrlistbulk(fd, (&raw mut list).cast(), buf, BUF, 0) };
        if n < 0 {
            return None;
        }
        if n == 0 {
            break;
        }
        // SAFETY: `buf` holds BUF initialized bytes (zeroed, then filled by the kernel).
        let b = unsafe { core::slice::from_raw_parts(buf as *const u8, BUF) };
        let mut at = 0usize;
        for _ in 0..n {
            let mut r = Rd { b, at };
            let len = r.u32()? as usize;
            let e = b.get(at..at.checked_add(len)?)?;
            if len < 4 {
                return None;
            }
            at += len;
            let Some((name, attr)) = parse_entry(e, dir_dev) else {
                continue;
            };
            let entry = Entry {
                attr,
                name_off: names.len as u32,
                name_len: name.len() as u32,
                hash: fnv(name),
            };
            if entries.len >= MAX_SWEEP_ENTRIES || !names.extend(name) || !entries.push(entry) {
                return None;
            }
        }
    }
    build(entries, names)
}

#[cfg(not(target_os = "macos"))]
pub fn read(_dirfd: i32, _dir_dev: u64) -> Option<Sweep> {
    None
}

fn build(mut entries: Grow<Entry>, mut names: Grow<u8>) -> Option<Sweep> {
    let count = entries.len;
    let slots = (count * 2).next_power_of_two().max(16);
    // SAFETY: zeroed allocation of `slots` u32 (0 = empty slot), checked below.
    let table = unsafe { libc::calloc(slots, 4) } as *mut u32;
    if table.is_null() {
        return None;
    }
    let mask = slots - 1;
    for k in 0..count {
        // SAFETY: entries 0..count were written.
        let h = unsafe { (*entries.p.add(k)).hash };
        let mut i = h as usize & mask;
        // SAFETY: `i` is masked into the table; at most half of it is used, so a free slot exists.
        unsafe {
            while *table.add(i) != 0 {
                i = (i + 1) & mask;
            }
            *table.add(i) = k as u32 + 1;
        }
    }
    Some(Sweep {
        entries: entries.take(),
        count,
        names: names.take(),
        table,
        mask,
    })
}

/// The process's switch: `VMMATE_DIRBULK=1`, and patch 0037's VFS not turned off
/// (`VMMATE_VFS=0`). Read once, like ntdll's other switches (-1 = not read yet).
static ON: AtomicI32 = AtomicI32::new(-1);

/// Is `name` set with `first` as its first byte?
fn env_is(name: &CStr, first: u8) -> bool {
    // SAFETY: a NUL-terminated name; the value is only read, at most its first byte.
    let v = unsafe { libc::getenv(name.as_ptr()) };
    // SAFETY: a non-NULL getenv result is a NUL-terminated string.
    !v.is_null() && unsafe { *v } as u8 == first
}

pub fn enabled() -> bool {
    let v = ON.load(Ordering::Relaxed);
    if v >= 0 {
        return v == 1;
    }
    let on = env_is(c"VMMATE_DIRBULK", b'1') && !env_is(c"VMMATE_VFS", b'0');
    ON.store(on as i32, Ordering::Relaxed);
    on
}

/// The process's file-change generation: bumped by every change this process makes to a file
/// that does not move its directory's state (writes, set information, truncating opens, xattr
/// writes). A sweep taken before a bump is dropped.
static GEN: AtomicU32 = AtomicU32::new(0);

pub fn file_changed() {
    if enabled() {
        GEN.fetch_add(1, Ordering::Release);
    }
}

/// NtCreateFile dispositions that truncate an existing file: FILE_SUPERSEDE, FILE_OVERWRITE,
/// FILE_OVERWRITE_IF.
pub fn truncates(disposition: u32) -> bool {
    matches!(disposition, 0 | 4 | 5)
}

/// A sweep serves the later calls of its scan for at most this long.
pub const MAX_AGE_NS: u64 = 100_000_000;
/// Scans returning fewer entries are not swept: the sweep's fixed cost (open, close, one call)
/// loses below this (docs/designs/opt-launch-dirbulk.md, Measurements).
pub const MIN_ENTRIES: u32 = 64;

/// What one `prepare` did (returned to ntdll for its +vfs trace).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum Step {
    /// The switch is off.
    Off = 0,
    /// This scan already had its sweep, or chose none: stat each entry.
    Idle = 1,
    /// Not worth a sweep (too few entries, or a masked scan returning under a quarter of the
    /// directory, or the directory's size unknown).
    Refused = 2,
    /// A sweep was taken (or the kernel refused it: then the scan stats each entry).
    Swept = 3,
    /// The scan's sweep still stands.
    Kept = 4,
    DroppedOld = 5,
    DroppedFileChanged = 6,
    DroppedDirChanged = 7,
    /// The directory's fstat failed: no sweep for the rest of the scan.
    NoStat = 8,
}

/// The state seen at the start of one NtQueryDirectoryFile call.
#[derive(Clone, Copy)]
pub struct Now {
    pub ns: u64,
    /// `GEN`, read before the directory's fstat.
    pub generation: u32,
    /// The directory's fstat state, `None` if fstat failed.
    pub stamp: Option<Stamp>,
}

/// One directory scan's sweep state (ntdll's struct dir_data holds it).
#[derive(Default)]
pub struct Scan {
    sweep: Option<Sweep>,
    taken_ns: u64,
    generation: u32,
    stamp: Option<Stamp>,
    /// This scan had its sweep or chose none.
    done: bool,
}

impl Scan {
    /// Before a call of the scan reads entries: get, keep or drop the scan's sweep. One sweep per
    /// scan (its first call, or a restart), only when the call has at least [`MIN_ENTRIES`] entries
    /// left and the scan's `matched` names are at least a quarter of the directory's `total`; it
    /// serves later calls while the directory's state and the file-change generation are unchanged
    /// and it is younger than [`MAX_AGE_NS`], after which the rest of the scan stats each entry.
    pub fn prepare(
        &mut self,
        restart: bool,
        now: Now,
        remaining: u32,
        matched: u32,
        total: u32,
        sweep: impl FnOnce() -> Option<Sweep>,
    ) -> Step {
        if restart {
            self.sweep = None;
            self.done = false;
        }
        if self.idle(false) {
            return Step::Idle;
        }
        let Some(stamp) = now.stamp else {
            self.sweep = None;
            self.done = true;
            return Step::NoStat;
        };
        if self.sweep.is_some() {
            let step = if now.ns.wrapping_sub(self.taken_ns) > MAX_AGE_NS {
                Step::DroppedOld
            } else if now.generation != self.generation {
                Step::DroppedFileChanged
            } else if self.stamp != Some(stamp) {
                Step::DroppedDirChanged
            } else {
                return Step::Kept;
            };
            self.sweep = None;
            return step;
        }
        self.done = true;
        if total == 0 || remaining < MIN_ENTRIES || (matched as u64) * 4 < total as u64 {
            return Step::Refused;
        }
        self.sweep = sweep();
        self.taken_ns = now.ns;
        self.generation = now.generation;
        self.stamp = Some(stamp);
        Step::Swept
    }

    /// Will this call stat each entry without looking at the directory (the scan had its sweep,
    /// or chose none, and is not restarting)?
    pub fn idle(&self, restart: bool) -> bool {
        !restart && self.done && self.sweep.is_none()
    }

    /// What `lstat` answers for `name`, if the scan's sweep stands for it.
    pub fn find(&self, name: &[u8]) -> Option<BulkAttr> {
        self.sweep.as_ref()?.find(name)
    }
}

fn stamp_of(st: &libc::stat) -> Stamp {
    Stamp {
        mtime_ns: (st.st_mtime as u64)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(st.st_mtime_nsec as u64),
        ctime_ns: (st.st_ctime as u64)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(st.st_ctime_nsec as u64),
        size: st.st_size as u64,
        nlink: st.st_nlink as u64,
    }
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid out pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64)
        .wrapping_mul(1_000_000_000)
        .wrapping_add(ts.tv_nsec as u64)
}

/// The `struct stat` that `lstat` gives for a swept entry (the fields ntdll reads; the rest 0).
#[cfg(target_os = "macos")]
pub fn fill_stat(a: &BulkAttr, st: &mut libc::stat) -> bool {
    // SAFETY: struct stat is plain data; all-zero is a valid value.
    *st = unsafe { core::mem::zeroed() };
    st.st_dev = a.dev as i32;
    st.st_ino = a.ino;
    st.st_mode = a.mode as libc::mode_t;
    st.st_nlink = a.nlink as libc::nlink_t;
    st.st_size = a.size as i64;
    st.st_blocks = a.alloc.div_ceil(512) as i64;
    st.st_atime = a.atime[0];
    st.st_atime_nsec = a.atime[1];
    st.st_mtime = a.mtime[0];
    st.st_mtime_nsec = a.mtime[1];
    st.st_ctime = a.ctime[0];
    st.st_ctime_nsec = a.ctime[1];
    st.st_birthtime = a.btime[0];
    st.st_birthtime_nsec = a.btime[1];
    true
}

#[cfg(not(target_os = "macos"))]
pub fn fill_stat(_a: &BulkAttr, _st: &mut libc::stat) -> bool {
    false
}

/// `vmm_vfs_bulk_prepare(&scan, dirfd, restart, pos, count, total)`: before an
/// NtQueryDirectoryFile call reads entries pos..count of its scan (`total`: entries of the whole
/// directory listing, 0 = unknown) from the directory open at `dirfd`, get, keep or drop the scan's
/// sweep ([`Scan::prepare`]). `*scan` is NULL or the scan's state, allocated here on first use.
/// Returns the [`Step`].
///
/// # Safety
/// `scan` must point to NULL or to a state from this function, not yet freed; the caller holds
/// Wine's dir_mutex (one thread per scan).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_bulk_prepare(
    scan: *mut *mut c_void,
    dirfd: i32,
    restart: i32,
    pos: u32,
    count: u32,
    total: u32,
) -> i32 {
    if scan.is_null() || !enabled() {
        return Step::Off as i32;
    }
    // SAFETY: caller contract.
    let mut p = unsafe { *scan } as *mut Scan;
    if p.is_null() {
        // SAFETY: plain allocation for one Scan, checked below.
        p = unsafe { libc::malloc(core::mem::size_of::<Scan>()) } as *mut Scan;
        if p.is_null() {
            return Step::Off as i32;
        }
        // SAFETY: `p` has room for one Scan (malloc aligns for any type); `scan` is writable.
        unsafe {
            p.write(Scan::default());
            *scan = p.cast();
        }
    }
    // SAFETY: `p` is a live Scan used by this thread only (dir_mutex).
    let s = unsafe { &mut *p };
    if s.idle(restart != 0) {
        return Step::Idle as i32; // no fstat for a scan that will not sweep again
    }
    let generation = GEN.load(Ordering::Acquire);
    let ns = monotonic_ns();
    // SAFETY: struct stat is plain data; all-zero is a valid value.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: a valid out pointer.
    let stamp = (unsafe { libc::fstat(dirfd, &mut st) } == 0).then(|| stamp_of(&st));
    let dev = st.st_dev as i64 as u64;
    let now = Now {
        ns,
        generation,
        stamp,
    };
    s.prepare(
        restart != 0,
        now,
        count.saturating_sub(pos),
        count,
        total,
        || read(dirfd, dev),
    ) as i32
}

/// `vmm_vfs_bulk_stat(scan, name, st)`: 1 with `*st` (a `struct stat`) filled with what `lstat`
/// answers for `name` when the scan's sweep stands for it, else 0 (stat it).
///
/// # Safety
/// `scan` must be NULL or a live state from `vmm_vfs_bulk_prepare`, `name` NUL-terminated, `st` a
/// writable `struct stat`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_bulk_stat(
    scan: *mut c_void,
    name: *const libc::c_char,
    st: *mut c_void,
) -> i32 {
    if name.is_null() || st.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let Some(s) = (unsafe { (scan as *const Scan).as_ref() }) else {
        return 0;
    };
    // SAFETY: `name` is NUL-terminated (caller).
    let n = unsafe { CStr::from_ptr(name) }.to_bytes();
    let Some(a) = s.find(n) else {
        return 0;
    };
    // SAFETY: `st` is a writable struct stat (caller).
    fill_stat(&a, unsafe { &mut *(st as *mut libc::stat) }) as i32
}

/// `vmm_vfs_bulk_count(scan)`: entries the scan's sweep stands for (0 without one).
///
/// # Safety
/// `scan` must be NULL or a live state from `vmm_vfs_bulk_prepare`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_bulk_count(scan: *mut c_void) -> u32 {
    // SAFETY: caller contract.
    unsafe { (scan as *const Scan).as_ref() }
        .and_then(|s| s.sweep.as_ref())
        .map_or(0, |w| w.len() as u32)
}

/// `vmm_vfs_bulk_free(scan)`.
///
/// # Safety
/// `scan` must be NULL or from `vmm_vfs_bulk_prepare`, freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vfs_bulk_free(scan: *mut c_void) {
    let p = scan as *mut Scan;
    if p.is_null() {
        return;
    }
    // SAFETY: `p` holds a Scan written by vmm_vfs_bulk_prepare: drop it in place, then free it.
    unsafe {
        ptr::drop_in_place(p);
        libc::free(p.cast());
    }
}

/// `vmm_vfs_file_changed()`: this process changed a file without moving its directory's state
/// (NtWriteFile, NtWriteFileGather, NtSetInformationFile, xattr writes).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vfs_file_changed() {
    file_changed();
}

/// `vmm_vfs_file_opened(disposition)`: NtCreateFile with this disposition (truncating ones count as
/// a change).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vfs_file_opened(disposition: u32) {
    if truncates(disposition) {
        file_changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packed entry laid out as getattrlistbulk lays it out for `abi::COMMON` / `DIR` / `FILE`.
    fn packed(name: &[u8], objtype: u32, flags: u32, tail: &[u32], err: Option<u32>) -> Vec<u8> {
        use abi::*;
        let push = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_ne_bytes());
        let mut v: Vec<u8> = vec![0; 4];
        let mut common = COMMON & !ATTR_CMN_ERROR;
        if err.is_some() {
            common |= ATTR_CMN_ERROR;
        }
        push(&mut v, common);
        push(&mut v, 0);
        push(&mut v, if objtype == VDIR { DIR } else { 0 });
        push(&mut v, if objtype == VREG { FILE } else { 0 });
        push(&mut v, 0);
        if let Some(e) = err {
            push(&mut v, e);
        }
        let name_ref = v.len();
        push(&mut v, 0); // offset, set below
        push(&mut v, name.len() as u32 + 1);
        push(&mut v, 7); // devid
        push(&mut v, objtype);
        for t in 1..=4u32 {
            v.extend_from_slice(&(1000 + t as u64).to_ne_bytes());
            v.extend_from_slice(&(10 * t as u64).to_ne_bytes());
        }
        push(&mut v, 0o644);
        push(&mut v, flags);
        v.extend_from_slice(&(42u64 | 1 << 32).to_ne_bytes());
        for &x in tail {
            push(&mut v, x);
        }
        let off = (v.len() - name_ref) as u32;
        v[name_ref..name_ref + 4].copy_from_slice(&off.to_ne_bytes());
        v.extend_from_slice(name);
        v.push(0);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
        let len = v.len() as u32;
        v[..4].copy_from_slice(&len.to_ne_bytes());
        v
    }

    /// link count 1, alloc size 4096, data length 1234 (8-byte values as two native words)
    fn file_tail(links: u32) -> [u32; 5] {
        let w = |x: u64| -> [u32; 2] {
            let b = x.to_ne_bytes();
            [
                u32::from_ne_bytes([b[0], b[1], b[2], b[3]]),
                u32::from_ne_bytes([b[4], b[5], b[6], b[7]]),
            ]
        };
        let (a, s) = (w(4096), w(1234));
        [links, a[0], a[1], s[0], s[1]]
    }

    #[test]
    fn parse_layout() {
        use abi::*;
        let f = packed(b"a.txt", VREG, 0, &file_tail(1), None);
        let (n, a) = parse_entry(&f, 7).expect("regular file");
        assert_eq!(n, b"a.txt");
        assert_eq!(a.ino, 42 | 1 << 32);
        assert_eq!(
            (a.mode, a.nlink, a.size, a.alloc),
            (S_IFREG | 0o644, 1, 1234, 4096)
        );
        assert_eq!(a.btime, [1001, 10], "crtime comes first");
        assert_eq!(a.mtime, [1002, 20]);
        assert_eq!(a.ctime, [1003, 30]);
        assert_eq!(a.atime, [1004, 40]);
        let d = packed(b"sub", VDIR, 0, &[0], None);
        let (_, da) = parse_entry(&d, 7).expect("plain dir");
        assert_eq!((da.mode, da.size, da.alloc), (S_IFDIR | 0o644, 0, 0));
        assert!(
            parse_entry(&packed(b"mnt", VDIR, 0, &[1], None), 7).is_none(),
            "mount point"
        );
        assert!(
            parse_entry(&packed(b"t", VDIR, 0, &[2], None), 7).is_none(),
            "trigger"
        );
        assert!(parse_entry(&d, 8).is_none(), "other device");
        assert!(
            parse_entry(&packed(b"l", 5, 0, &[], None), 7).is_none(),
            "symlink (VLNK)"
        );
        assert!(
            parse_entry(&packed(b"h", VREG, 0, &file_tail(2), None), 7).is_none(),
            "hard link"
        );
        for fl in [UF_COMPRESSED, SF_FIRMLINK, SF_DATALESS] {
            assert!(parse_entry(&packed(b"x", VREG, fl, &file_tail(1), None), 7).is_none());
        }
        assert!(
            parse_entry(&packed(b"e", VREG, 0, &file_tail(1), Some(13)), 7).is_none(),
            "per-entry error"
        );
        let ok = packed(b"ok", VREG, 0, &file_tail(1), Some(0));
        assert_eq!(parse_entry(&ok, 7).expect("error word 0").1.size, 1234);
        // truncated entries and a name reference outside the entry are refused, never read past
        for cut in [4, 20, 40, 100, f.len() - 8] {
            assert!(parse_entry(&f[..cut], 7).is_none(), "cut at {cut}");
        }
        let mut bad = f.clone();
        bad[24..28].copy_from_slice(&0x7fff_0000u32.to_ne_bytes());
        assert!(parse_entry(&bad, 7).is_none(), "name outside the entry");
        bad[24..28].copy_from_slice(&(-28i32 as u32).to_ne_bytes());
        assert!(parse_entry(&bad, 7).is_none(), "name before the entry");
        // a regular file without its file attributes is not trusted
        let mut nofile = f.clone();
        nofile[16..20].copy_from_slice(&0u32.to_ne_bytes());
        assert!(parse_entry(&nofile, 7).is_none());
    }

    #[test]
    fn index_lookup() {
        let mut entries: Grow<Entry> = Grow::new();
        let mut names: Grow<u8> = Grow::new();
        let list: Vec<Vec<u8>> = (0..1000)
            .map(|i| format!("f{i}.dll").into_bytes())
            .collect();
        for (i, n) in list.iter().enumerate() {
            let e = Entry {
                attr: BulkAttr {
                    ino: i as u64,
                    ..BulkAttr::default()
                },
                name_off: names.len as u32,
                name_len: n.len() as u32,
                hash: fnv(n),
            };
            assert!(names.extend(n) && entries.push(e));
        }
        let s = build(entries, names).expect("built");
        assert_eq!(s.len(), 1000);
        for (i, n) in list.iter().enumerate() {
            assert_eq!(s.find(n).map(|a| a.ino), Some(i as u64));
        }
        assert!(s.find(b"f1000.dll").is_none());
        assert!(s.find(b"F1.DLL").is_none(), "exact bytes only");
        assert!(s.find(b"").is_none());
        let empty = build(Grow::new(), Grow::new()).expect("empty");
        assert!(empty.is_empty() && empty.find(b"x").is_none());
        // the C entry points refuse NULLs without reading anything
        let mut st = [0u8; 256];
        // SAFETY: NULL scan, a NUL-terminated name and a writable buffer larger than struct stat.
        let found =
            unsafe { vmm_vfs_bulk_stat(ptr::null_mut(), c"x".as_ptr(), st.as_mut_ptr().cast()) };
        assert_eq!(found, 0);
        // SAFETY: NULL scan.
        assert_eq!(unsafe { vmm_vfs_bulk_count(ptr::null_mut()) }, 0);
        // SAFETY: NULL is accepted.
        unsafe { vmm_vfs_bulk_free(ptr::null_mut()) };
    }

    fn stamp(m: u64) -> Stamp {
        Stamp {
            mtime_ns: m,
            ctime_ns: m,
            size: 96,
            nlink: 3,
        }
    }

    fn some_sweep() -> Option<Sweep> {
        build(Grow::new(), Grow::new())
    }

    /// The decisions file.c used to make, now made here: when to sweep, how long a sweep stands,
    /// and what drops it.
    #[test]
    fn scan_rules() {
        let at = |ns: u64, generation: u32, m: u64| Now {
            ns,
            generation,
            stamp: Some(stamp(m)),
        };
        // too few entries, a masked scan under a quarter, an unknown directory size: no sweep, and
        // none later in the scan
        for (remaining, matched, total) in [(63, 63, 63), (100, 100, 401), (100, 100, 0)] {
            let mut s = Scan::default();
            let mut called = false;
            let step = s.prepare(false, at(0, 0, 1), remaining, matched, total, || {
                called = true;
                some_sweep()
            });
            assert_eq!(step, Step::Refused, "{remaining} {matched} {total}");
            assert!(!called);
            assert_eq!(
                s.prepare(false, at(1, 0, 1), 1000, 1000, 1000, some_sweep),
                Step::Idle
            );
        }
        // a quarter exactly is enough
        let mut s = Scan::default();
        assert_eq!(
            s.prepare(false, at(0, 0, 1), 100, 100, 400, some_sweep),
            Step::Swept
        );
        // kept while young, generation and directory unchanged
        assert_eq!(
            s.prepare(false, at(MAX_AGE_NS, 0, 1), 64, 100, 400, || unreachable!()),
            Step::Kept
        );
        assert!(s.sweep.is_some());
        // too old: dropped, and the rest of the scan stats each entry
        assert_eq!(
            s.prepare(
                false,
                at(MAX_AGE_NS + 1, 0, 1),
                64,
                100,
                400,
                || unreachable!()
            ),
            Step::DroppedOld
        );
        assert!(s.sweep.is_none());
        assert_eq!(
            s.prepare(
                false,
                at(MAX_AGE_NS + 2, 0, 1),
                64,
                100,
                400,
                || unreachable!()
            ),
            Step::Idle
        );
        // a restart sweeps again
        assert_eq!(
            s.prepare(true, at(10, 5, 1), 100, 100, 100, some_sweep),
            Step::Swept
        );
        assert_eq!(
            s.prepare(false, at(11, 6, 1), 100, 100, 100, || unreachable!()),
            Step::DroppedFileChanged
        );
        assert_eq!(
            s.prepare(true, at(20, 6, 1), 100, 100, 100, some_sweep),
            Step::Swept
        );
        assert_eq!(
            s.prepare(false, at(21, 6, 2), 100, 100, 100, || unreachable!()),
            Step::DroppedDirChanged
        );
        // fstat failed: no sweep for the rest of the scan
        assert_eq!(
            s.prepare(true, at(30, 6, 1), 100, 100, 100, some_sweep),
            Step::Swept
        );
        let lost = Now {
            ns: 31,
            generation: 6,
            stamp: None,
        };
        assert_eq!(
            s.prepare(false, lost, 100, 100, 100, || unreachable!()),
            Step::NoStat
        );
        assert_eq!(
            s.prepare(false, at(32, 6, 1), 100, 100, 100, || unreachable!()),
            Step::Idle
        );
        // the kernel refused the sweep: the scan stats each entry
        let mut s = Scan::default();
        assert_eq!(
            s.prepare(false, at(0, 0, 1), 100, 100, 100, || None),
            Step::Swept
        );
        assert_eq!(
            s.prepare(false, at(1, 0, 1), 100, 100, 100, || unreachable!()),
            Step::Idle
        );
        assert!(s.find(b"x").is_none());
    }

    #[test]
    fn dispositions() {
        // FILE_SUPERSEDE, FILE_OVERWRITE, FILE_OVERWRITE_IF truncate; OPEN, CREATE, OPEN_IF do not
        assert_eq!(
            (0..6).filter(|&d| truncates(d)).collect::<Vec<_>>(),
            [0, 4, 5]
        );
    }

    #[cfg(target_os = "macos")]
    mod host {
        use super::super::*;
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        use std::path::{Path, PathBuf};

        fn open_dir(p: &Path) -> (i32, u64) {
            let c = CString::new(p.as_os_str().as_bytes()).unwrap();
            // SAFETY: NUL-terminated path.
            let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
            assert!(fd >= 0, "open {p:?}");
            (fd, std::fs::metadata(p).unwrap().dev() as u64)
        }

        fn sweep(p: &Path) -> Sweep {
            let (fd, dev) = open_dir(p);
            let s = read(fd, dev).expect("sweep");
            // SAFETY: our descriptor.
            unsafe { libc::close(fd) };
            s
        }

        fn lstat(p: &Path) -> libc::stat {
            let c = CString::new(p.as_os_str().as_bytes()).unwrap();
            // SAFETY: a zeroed stat is a valid out buffer.
            let mut st: libc::stat = unsafe { core::mem::zeroed() };
            // SAFETY: NUL-terminated path, writable buffer.
            assert_eq!(unsafe { libc::lstat(c.as_ptr(), &mut st) }, 0, "{p:?}");
            st
        }

        /// Every swept entry answers what lstat answers in the fields ntdll reads, and every
        /// regular file with one link and every directory on the same device is swept unless it
        /// is one of the documented exclusions. Returns (swept, total).
        fn compare(dir: &Path) -> (usize, usize) {
            let s = sweep(dir);
            let dir_dev = std::fs::metadata(dir).unwrap().dev() as u64;
            let (mut swept, mut total) = (0, 0);
            for de in std::fs::read_dir(dir).unwrap() {
                let de = de.unwrap();
                total += 1;
                let st = lstat(&de.path());
                let kind = st.st_mode as u32 & libc::S_IFMT as u32;
                let Some(a) = s.find(de.file_name().as_bytes()) else {
                    let excl = abi::UF_COMPRESSED | abi::SF_FIRMLINK | abi::SF_DATALESS;
                    let plain_file = kind == abi::S_IFREG && st.st_nlink == 1;
                    if plain_file && st.st_dev as u64 == dir_dev {
                        assert!(st.st_flags & excl != 0, "{:?} not swept", de.path());
                    }
                    continue;
                };
                swept += 1;
                // SAFETY: struct stat is plain data; all-zero is a valid value.
                let mut got: libc::stat = unsafe { core::mem::zeroed() };
                assert!(fill_stat(&a, &mut got));
                assert_same(&got, &st, kind == abi::S_IFDIR, &de.path());
            }
            (swept, total)
        }

        /// The fields ntdll reads (fill_file_info, is_ignored_file, the xattr absence table); size,
        /// allocation and link count only for files (directories report 0 and 1).
        fn assert_same(got: &libc::stat, want: &libc::stat, is_dir: bool, p: &Path) {
            let key = |s: &libc::stat| {
                (
                    s.st_dev,
                    s.st_ino,
                    s.st_mode,
                    [s.st_atime, s.st_atime_nsec, s.st_mtime, s.st_mtime_nsec],
                    [
                        s.st_ctime,
                        s.st_ctime_nsec,
                        s.st_birthtime,
                        s.st_birthtime_nsec,
                    ],
                )
            };
            assert_eq!(key(got), key(want), "{p:?}");
            if !is_dir {
                assert_eq!(
                    (got.st_nlink, got.st_size, got.st_blocks),
                    (want.st_nlink, want.st_size, want.st_blocks),
                    "{p:?}"
                );
            }
        }

        /// The C entry points as file.c calls them: a scan's first call sweeps, a later call keeps
        /// the sweep and gets lstat's answers, a file change drops it for the rest of the scan,
        /// a restart sweeps again.
        #[test]
        fn ffi_scan() {
            ON.store(1, Ordering::Relaxed);
            let d = tmp("ffi");
            for i in 0..100 {
                std::fs::write(d.join(format!("f{i:03}.dll")), vec![1u8; i * 100]).unwrap();
            }
            let (fd, _) = open_dir(&d);
            let mut scan: *mut c_void = ptr::null_mut();
            let call = |scan: &mut *mut c_void, restart: i32, pos: u32| {
                // SAFETY: `scan` is NULL or from this function; our descriptor; this thread only.
                unsafe { vmm_vfs_bulk_prepare(scan, fd, restart, pos, 102, 102) }
            };
            assert_eq!(call(&mut scan, 1, 0), Step::Swept as i32);
            // SAFETY: a live scan.
            assert_eq!(unsafe { vmm_vfs_bulk_count(scan) }, 100);
            assert_eq!(call(&mut scan, 0, 30), Step::Kept as i32);
            let name = CString::new("f042.dll").unwrap();
            // SAFETY: struct stat is plain data; all-zero is a valid value.
            let mut st: libc::stat = unsafe { core::mem::zeroed() };
            // SAFETY: a live scan, a NUL-terminated name, a writable struct stat.
            let found = unsafe { vmm_vfs_bulk_stat(scan, name.as_ptr(), (&raw mut st).cast()) };
            assert_eq!(found, 1);
            assert_same(&st, &lstat(&d.join("f042.dll")), false, &d);
            // SAFETY: as above; "." is never swept.
            let dot = unsafe { vmm_vfs_bulk_stat(scan, c".".as_ptr(), (&raw mut st).cast()) };
            assert_eq!(dot, 0);
            vmm_vfs_file_opened(1); // FILE_OPEN: no change
            assert_eq!(call(&mut scan, 0, 40), Step::Kept as i32);
            vmm_vfs_file_changed();
            assert_eq!(call(&mut scan, 0, 50), Step::DroppedFileChanged as i32);
            // SAFETY: as above.
            let gone = unsafe { vmm_vfs_bulk_stat(scan, name.as_ptr(), (&raw mut st).cast()) };
            assert_eq!(gone, 0, "the rest of the scan stats each entry");
            assert_eq!(call(&mut scan, 0, 60), Step::Idle as i32);
            assert_eq!(call(&mut scan, 1, 0), Step::Swept as i32);
            vmm_vfs_file_opened(4); // FILE_OVERWRITE truncates
            assert_eq!(call(&mut scan, 0, 10), Step::DroppedFileChanged as i32);
            // SAFETY: from vmm_vfs_bulk_prepare, freed once; our descriptor.
            unsafe {
                vmm_vfs_bulk_free(scan);
                libc::close(fd);
            }
            std::fs::remove_dir_all(&d).unwrap();
        }

        fn tmp(tag: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("vmm-dirbulk-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        #[test]
        fn sweep_matches_lstat() {
            let d = tmp("cmp");
            std::fs::write(d.join("empty"), b"").unwrap();
            std::fs::write(d.join("small.txt"), b"hello").unwrap();
            std::fs::write(d.join("big.bin"), vec![7u8; 200_000]).unwrap();
            std::fs::write(d.join("Ünïcode ñame.dll"), b"x").unwrap();
            std::fs::create_dir(d.join("sub")).unwrap();
            std::fs::write(d.join("linked"), b"l").unwrap();
            std::fs::hard_link(d.join("linked"), d.join("linked2")).unwrap();
            std::os::unix::fs::symlink("small.txt", d.join("sym")).unwrap();
            std::os::unix::fs::symlink("sub", d.join("symdir")).unwrap();
            let ro = d.join("readonly");
            std::fs::write(&ro, b"r").unwrap();
            let mut p = std::fs::metadata(&ro).unwrap().permissions();
            p.set_readonly(true);
            std::fs::set_permissions(&ro, p).unwrap();
            let s = sweep(&d);
            for n in [
                "empty",
                "small.txt",
                "big.bin",
                "Ünïcode ñame.dll",
                "sub",
                "readonly",
            ] {
                assert!(s.find(n.as_bytes()).is_some(), "{n} swept");
            }
            for n in ["linked", "linked2", "sym", "symdir", ".", ".."] {
                assert!(s.find(n.as_bytes()).is_none(), "{n} left to lstat");
            }
            assert_eq!(s.find(b"readonly").unwrap().mode & 0o222, 0);
            assert_eq!(compare(&d), (6, 10));
            std::fs::remove_dir_all(&d).unwrap();
        }

        /// The same on real trees: this crate, /usr/lib (compressed system files, symlinks) and /
        /// (firmlinks, the devfs mount point).
        #[test]
        fn sweep_matches_lstat_on_real_dirs() {
            let here = Path::new(env!("CARGO_MANIFEST_DIR"));
            for d in [
                here,
                &here.join("src"),
                Path::new("/usr/lib"),
                Path::new("/"),
            ] {
                let (swept, total) = compare(d);
                println!("DIRBULK {d:?}: {swept} of {total} entries swept");
            }
        }

        /// Wall time of one listing's attributes: lstat per entry plus stat("<sub>/..") per
        /// subdirectory, as ntdll does, against one sweep plus a lookup per name.
        /// `cargo test --release -p vmmate-ntmem --lib -- --ignored --nocapture sweep_speed` (a debug
        /// build times the unoptimized parser, not the kernel).
        #[test]
        #[ignore = "timing, run by hand"]
        fn sweep_speed() {
            let d = tmp("speed");
            for i in 0..5000 {
                if i % 10 == 0 {
                    std::fs::create_dir(d.join(format!("dir{i:05}"))).unwrap();
                } else {
                    std::fs::write(d.join(format!("file{i:05}.dat")), b"0123456789").unwrap();
                }
            }
            let names: Vec<CString> = std::fs::read_dir(&d)
                .unwrap()
                .map(|e| CString::new(e.unwrap().file_name().as_bytes()).unwrap())
                .collect();
            let (fd, dev) = open_dir(&d);
            let rounds = 20;
            let (mut best_stat, mut best_bulk) = (u128::MAX, u128::MAX);
            for _ in 0..rounds {
                let t = std::time::Instant::now();
                for n in &names {
                    // SAFETY: a zeroed stat is a valid out buffer.
                    let mut st: libc::stat = unsafe { core::mem::zeroed() };
                    // SAFETY: valid descriptor, NUL-terminated name, writable buffer.
                    unsafe { libc::fstatat(fd, n.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
                    if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                        let mut parent = n.as_bytes().to_vec();
                        parent.extend_from_slice(b"/..");
                        let p = CString::new(parent).unwrap();
                        // SAFETY: as above.
                        unsafe { libc::fstatat(fd, p.as_ptr(), &mut st, 0) };
                    }
                }
                best_stat = best_stat.min(t.elapsed().as_micros());
                let t = std::time::Instant::now();
                let s = read(fd, dev).expect("sweep");
                for n in &names {
                    std::hint::black_box(s.find(n.as_bytes()));
                }
                best_bulk = best_bulk.min(t.elapsed().as_micros());
                assert_eq!(s.len(), 5000);
            }
            println!(
                "DIRBULK 5000 entries: lstat+parent stat {best_stat} us, sweep+lookup {best_bulk} us (best of {rounds})"
            );
            // SAFETY: our descriptor.
            unsafe { libc::close(fd) };
            std::fs::remove_dir_all(&d).unwrap();
        }
    }
}
