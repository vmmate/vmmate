// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.4f: named permanent sections opened in the process (docs/designs/k5-sections.md §12).
//!
//! The loader opens every DLL it can from the KnownDlls object directory (`NtOpenSection` relative
//! to that directory's handle, `MAXIMUM_ALLOWED`). wineboot creates those sections once, permanent,
//! without a security descriptor; afterwards each is the same object for every process: its name,
//! its `get_mapping_info` answer, its file. So the server publishes such a section the first time a
//! process opens it through a request, in a catalogue in the view-queue file: the directory it is
//! in and its own name, the object's identity (as the K2 mirror shows it), the access
//! `MAXIMUM_ALLOWED` grants (an object without a security descriptor grants everything), the file
//! (Unix path, device and inode) and the kept answer.
//!
//! A later `NtOpenSection` of that name relative to a handle of that directory is answered in the
//! process: a handle from the K5.4b pool, the answer kept with it (K5.2), the file opened by its path
//! (checked against the device and inode) as the section's descriptor, and a queued op 5 record with
//! which the server places the same object at that handle before it handles any request.
//!
//! An entry goes when its object stops being permanent or its security changes (handle.c), and
//! only permanent objects without a security descriptor, images with their map address settled and
//! no shared sections, are published. Entries are written under a seqlock; readers copy and check.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

pub const ENTRIES: usize = 128;
pub const ENTRY: usize = 2048;
const HEADER: usize = 64;
pub const SIZE: usize = HEADER + ENTRIES * ENTRY;

const H_MAGIC: usize = 0;
const MAGIC: u64 = u64::from_le_bytes(*b"VMMKOBJ1");

const E_SEQ: usize = 0;
const E_STATE: usize = 4;
const E_DIR: usize = 8;
const E_OBJ: usize = 16;
const E_ACCESS: usize = 24;
const E_NAME_LEN: usize = 28;
const E_DEV: usize = 32;
const E_INO: usize = 40;
const E_PATH_LEN: usize = 48;
const E_BLOB_LEN: usize = 52;
/// The open mode of the server's descriptor (O_RDONLY / O_RDWR): the process opens the file so.
const E_MODE: usize = 56;
/// How many times the server published into this slot (a record names the publication it opened).
const E_PUB: usize = 60;
const E_NAME: usize = 64;
pub const NAME_MAX: usize = 256;
const E_PATH: usize = E_NAME + NAME_MAX;
pub const PATH_MAX: usize = 704;
const E_BLOB: usize = E_PATH + PATH_MAX;
pub const BLOB_MAX: usize = ENTRY - E_BLOB;
const _: () = assert!(BLOB_MAX >= super::info::MAX_DATA);

/// A copied, consistent entry.
#[derive(Clone)]
pub struct Entry {
    pub dir: u64,
    pub obj: u64,
    pub access: u32,
    pub mode: u32,
    /// The slot's publication count when this entry was written.
    pub publish: u32,
    pub dev: u64,
    pub ino: u64,
    pub name: [u8; NAME_MAX],
    pub name_len: usize,
    pub path: [u8; PATH_MAX],
    pub path_len: usize,
    pub blob: [u8; BLOB_MAX],
    pub blob_len: usize,
}

#[derive(Clone, Copy)]
pub struct Area {
    pub base: *mut u8,
}

impl Area {
    fn a32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= SIZE && off.is_multiple_of(4));
        // SAFETY: inside the area, aligned; the mapping lives for the process.
        unsafe { &*self.base.add(off).cast::<AtomicU32>() }
    }
    fn a64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off + 8 <= SIZE && off.is_multiple_of(8));
        // SAFETY: as a32.
        unsafe { &*self.base.add(off).cast::<AtomicU64>() }
    }
    fn e(i: usize) -> usize {
        HEADER + i * ENTRY
    }
    fn bytes_in(&self, off: usize, out: &mut [u8]) {
        for (k, b) in out.iter_mut().enumerate() {
            // SAFETY: inside the area (callers bound the length); a racing writer is caught by
            // the seqlock check after the copy.
            *b = unsafe { core::ptr::read_volatile(self.base.add(off + k)) };
        }
    }
    fn bytes_out(&self, off: usize, data: &[u8]) {
        for (k, &b) in data.iter().enumerate() {
            // SAFETY: inside the area; only the server writes entries.
            unsafe { core::ptr::write_volatile(self.base.add(off + k), b) };
        }
    }

    pub fn format(&self) {
        self.a64(H_MAGIC).store(MAGIC, Ordering::Release);
    }
    pub fn valid(&self) -> bool {
        self.a64(H_MAGIC).load(Ordering::Acquire) == MAGIC
    }

    /// Server: writes entry `i` (valid) or clears it (`ent` None).
    pub fn write(&self, i: usize, ent: Option<&Entry>) {
        let e = Self::e(i);
        let seq = self.a32(e + E_SEQ);
        let odd = seq.load(Ordering::Relaxed) | 1;
        seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        match ent {
            None => self.a32(e + E_STATE).store(0, Ordering::Relaxed),
            Some(x) => {
                self.a64(e + E_DIR).store(x.dir, Ordering::Relaxed);
                self.a64(e + E_OBJ).store(x.obj, Ordering::Relaxed);
                self.a32(e + E_ACCESS).store(x.access, Ordering::Relaxed);
                self.a32(e + E_MODE).store(x.mode, Ordering::Relaxed);
                self.a32(e + E_PUB).store(x.publish, Ordering::Relaxed);
                self.a64(e + E_DEV).store(x.dev, Ordering::Relaxed);
                self.a64(e + E_INO).store(x.ino, Ordering::Relaxed);
                self.a32(e + E_NAME_LEN)
                    .store(x.name_len as u32, Ordering::Relaxed);
                self.a32(e + E_PATH_LEN)
                    .store(x.path_len as u32, Ordering::Relaxed);
                self.a32(e + E_BLOB_LEN)
                    .store(x.blob_len as u32, Ordering::Relaxed);
                self.bytes_out(e + E_NAME, &x.name[..x.name_len]);
                self.bytes_out(e + E_PATH, &x.path[..x.path_len]);
                self.bytes_out(e + E_BLOB, &x.blob[..x.blob_len]);
                self.a32(e + E_STATE).store(1, Ordering::Relaxed);
            }
        }
        seq.store(odd.wrapping_add(1), Ordering::Release);
    }

    /// A consistent copy of entry `i` when it is valid.
    pub fn read(&self, i: usize) -> Option<Entry> {
        if i >= ENTRIES {
            return None;
        }
        let e = Self::e(i);
        let seq = self.a32(e + E_SEQ);
        let s1 = seq.load(Ordering::Acquire);
        if s1 & 1 != 0 || self.a32(e + E_STATE).load(Ordering::Relaxed) != 1 {
            return None;
        }
        let name_len = self.a32(e + E_NAME_LEN).load(Ordering::Relaxed) as usize;
        let path_len = self.a32(e + E_PATH_LEN).load(Ordering::Relaxed) as usize;
        let blob_len = self.a32(e + E_BLOB_LEN).load(Ordering::Relaxed) as usize;
        if name_len > NAME_MAX || path_len > PATH_MAX || blob_len > BLOB_MAX {
            return None;
        }
        let mut x = Entry {
            dir: self.a64(e + E_DIR).load(Ordering::Relaxed),
            obj: self.a64(e + E_OBJ).load(Ordering::Relaxed),
            access: self.a32(e + E_ACCESS).load(Ordering::Relaxed),
            mode: self.a32(e + E_MODE).load(Ordering::Relaxed),
            publish: self.a32(e + E_PUB).load(Ordering::Relaxed),
            dev: self.a64(e + E_DEV).load(Ordering::Relaxed),
            ino: self.a64(e + E_INO).load(Ordering::Relaxed),
            name: [0; NAME_MAX],
            name_len,
            path: [0; PATH_MAX],
            path_len,
            blob: [0; BLOB_MAX],
            blob_len,
        };
        self.bytes_in(e + E_NAME, &mut x.name[..name_len]);
        self.bytes_in(e + E_PATH, &mut x.path[..path_len]);
        self.bytes_in(e + E_BLOB, &mut x.blob[..blob_len]);
        fence(Ordering::Acquire);
        (seq.load(Ordering::Relaxed) == s1).then_some(x)
    }

    /// The valid entry named `name` (UTF-16 bytes) in directory `dir`.
    ///
    /// K5.5: an entry is copied only when its directory, length and name match in place (each
    /// read is still checked against the entry's sequence word by [`Self::read`]); before, every
    /// lookup copied all 128 entries of 2 KiB byte by byte (about 18 us per `NtOpenSection`).
    pub fn find(&self, dir: u64, name: &[u8], case_insensitive: bool) -> Option<(usize, Entry)> {
        if name.len() > NAME_MAX {
            return None;
        }
        (0..ENTRIES).find_map(|i| {
            self.may_match(i, dir, name, case_insensitive)
                .then_some(())?;
            let x = self.read(i)?;
            (x.dir == dir && name_eq(&x.name[..x.name_len], name, case_insensitive))
                .then_some((i, x))
        })
    }

    /// A cheap, unchecked look at entry `i`: could it be `name` in `dir`? A torn read only makes
    /// [`Self::find`] copy the entry (and check it) or skip an entry being rewritten, which a
    /// lookup racing the server's write may do anyway.
    fn may_match(&self, i: usize, dir: u64, name: &[u8], case_insensitive: bool) -> bool {
        let e = Self::e(i);
        if self.a32(e + E_STATE).load(Ordering::Relaxed) != 1
            || self.a64(e + E_DIR).load(Ordering::Relaxed) != dir
            || self.a32(e + E_NAME_LEN).load(Ordering::Relaxed) as usize != name.len()
        {
            return false;
        }
        let mut buf = [0u8; NAME_MAX];
        self.bytes_in(e + E_NAME, &mut buf[..name.len()]);
        name_eq(&buf[..name.len()], name, case_insensitive)
    }
}

/// UTF-16 names equal (ASCII letters folded when case-insensitive; others compared exactly).
pub fn name_eq(a: &[u8], b: &[u8], case_insensitive: bool) -> bool {
    if a.len() != b.len() || !a.len().is_multiple_of(2) {
        return false;
    }
    a.chunks(2).zip(b.chunks(2)).all(|(x, y)| {
        let (x, y) = (
            u16::from_le_bytes([x[0], x[1]]),
            u16::from_le_bytes([y[0], y[1]]),
        );
        let fold = |c: u16| {
            if case_insensitive && (b'A' as u16..=b'Z' as u16).contains(&c) {
                c + 32
            } else {
                c
            }
        };
        fold(x) == fold(y)
    })
}

// ---------------------------------------------------------------- wineserver side

fn server_area() -> Option<Area> {
    let base = super::views::server_base()?;
    let a = Area {
        // SAFETY: the area lies inside the server's mapping of USED bytes.
        base: unsafe { base.add(super::views::KOBJ_OFF) },
    };
    a.valid().then_some(a)
}

/// 1 when the catalogue exists (the server then publishes and applies).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kobj_active() -> i32 {
    server_area().is_some() as i32
}

/// Publishes entry `slot` (the server picks free slots and keeps the object referenced).
///
/// # Safety
/// The pointers point to their lengths' readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_kobj_publish(
    slot: u32,
    dir: u64,
    obj: u64,
    access: u32,
    mode: u32,
    name: *const u8,
    name_len: u32,
    path: *const u8,
    path_len: u32,
    dev: u64,
    ino: u64,
    blob: *const u8,
    blob_len: u32,
) -> i32 {
    let Some(a) = server_area() else { return 0 };
    let (nl, pl, bl) = (name_len as usize, path_len as usize, blob_len as usize);
    if slot as usize >= ENTRIES || nl > NAME_MAX || pl > PATH_MAX || bl > BLOB_MAX || nl == 0 {
        return 0;
    }
    // identities as the K2 mirror publishes them
    let mask = crate::obj::layout::OBJ_MASK;
    let mut x = Entry {
        dir: dir & mask,
        obj: obj & mask,
        access,
        mode,
        publish: next_publication(slot as usize),
        dev,
        ino,
        name: [0; NAME_MAX],
        name_len: nl,
        path: [0; PATH_MAX],
        path_len: pl,
        blob: [0; BLOB_MAX],
        blob_len: bl,
    };
    // SAFETY: caller contract.
    unsafe {
        x.name[..nl].copy_from_slice(core::slice::from_raw_parts(name, nl));
        x.path[..pl].copy_from_slice(core::slice::from_raw_parts(path, pl));
        x.blob[..bl].copy_from_slice(core::slice::from_raw_parts(blob, bl));
    }
    a.write(slot as usize, Some(&x));
    1
}

/// Withdraws entry `slot`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kobj_withdraw(slot: u32) {
    if let Some(a) = server_area()
        && (slot as usize) < ENTRIES
    {
        next_publication(slot as usize);
        a.write(slot as usize, None);
    }
}

/// The server's own publication counts per slot (not read back from the shared mapping).
static PUBLISHED: [AtomicU32; ENTRIES] = [const { AtomicU32::new(0) }; ENTRIES];

fn next_publication(slot: usize) -> u32 {
    PUBLISHED[slot]
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1)
}

/// The current publication of slot `slot`: an op 5 record must name it (an object freed and a new
/// one published at the same address in the same slot would otherwise pass the identity check).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kobj_publication(slot: u32) -> u32 {
    PUBLISHED
        .get(slot as usize)
        .map_or(0, |p| p.load(Ordering::Relaxed))
}

// ---------------------------------------------------------------- client side

fn client_area() -> Option<Area> {
    let base = super::views::client_base()?;
    let a = Area {
        // SAFETY: the area lies inside the client's mapping of USED bytes.
        base: unsafe { base.add(super::views::KOBJ_OFF) },
    };
    a.valid().then_some(a)
}

/// `\KernelObjects\` in UTF-16.
const KERNEL_OBJECTS: [u8; 30] = {
    let s = b"\\KernelObjects\\";
    let mut o = [0u8; 30];
    let mut i = 0;
    while i < 15 {
        o[i * 2] = s[i];
        i += 1;
    }
    o
};
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const FD_TYPE_FILE: u32 = 1;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;

/// What the process grants for `access` on an object without a security descriptor whose
/// `MAXIMUM_ALLOWED` is `all`: None when it leaves it to the server.
fn granted(access: u32, all: u32) -> Option<u32> {
    let a = if access & MAXIMUM_ALLOWED != 0 {
        if access & !MAXIMUM_ALLOWED & 0xff00_0000 != 0 {
            return None;
        }
        all
    } else {
        if access & 0xff00_0000 != 0 {
            return None;
        }
        access
    };
    (a != 0).then_some(a)
}

/// The catalogue entry for an open of `name` relative to `root` (a live directory handle) with
/// `attributes`: (slot, entry, granted access). None: the request path.
fn lookup(root: u32, name: &[u8], attributes: u32, access: u32) -> Option<(usize, Entry, u32)> {
    if attributes & !OBJ_CASE_INSENSITIVE != 0 || name.is_empty() || !name.len().is_multiple_of(2) {
        return None;
    }
    let dir = if root != 0 {
        // a leaf name only (no path through further directories)
        if name.chunks(2).any(|c| c == b"\\\0") {
            return None;
        }
        let d = crate::obj::live(root)?;
        if d.ty != crate::obj::layout::ty::DIRECTORY_OBJECT {
            return None;
        }
        d.obj
    } else {
        // the server's own sections under \KernelObjects, by full name (published from
        // case-sensitive opens: only those are answered here)
        if attributes != 0 || !name.starts_with(&KERNEL_OBJECTS) {
            return None;
        }
        0
    };
    let area = client_area()?;
    let (slot, x) = area.find(dir, name, attributes & OBJ_CASE_INSENSITIVE != 0)?;
    let g = granted(access, x.access)?;
    Some((slot, x, g))
}

/// Opens the entry's file and checks it is the section's.
fn open_file(x: &Entry) -> Option<i32> {
    let mut p = [0u8; PATH_MAX + 1];
    p[..x.path_len].copy_from_slice(&x.path[..x.path_len]);
    // SAFETY: a NUL-terminated path; the descriptor is ours.
    unsafe {
        let mode = if x.mode as i32 & libc::O_ACCMODE == libc::O_RDWR {
            libc::O_RDWR
        } else {
            libc::O_RDONLY
        };
        let fd = libc::open(p.as_ptr().cast(), mode | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        let mut st: libc::stat = core::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 || st.st_dev as u64 != x.dev || st.st_ino != x.ino {
            libc::close(fd);
            return None;
        }
        Some(fd)
    }
}

/// `NtOpenSection(access, name relative to root, attributes)` in process. 1: opened, `*out` the
/// handle; 0: the request path (nothing changed).
///
/// # Safety
/// `name` points to `len` readable bytes; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_kobj_open(
    root: u32,
    name: *const u8,
    len: u32,
    attributes: u32,
    access: u32,
    out: *mut u32,
) -> i32 {
    use super::{bump, ctr};
    let f = super::vmm_sec_features();
    if f & super::SEC_KOBJ_LOCAL == 0 || f & super::SEC_VERIFY != 0 || name.is_null() {
        return 0;
    }
    let Some((ring, region)) = super::views::client_ring() else {
        return 0;
    };
    // SAFETY: caller contract.
    let name = unsafe { core::slice::from_raw_parts(name, len as usize) };
    let Some((slot, x, g)) = lookup(root, name, attributes, access) else {
        bump(ctr::KOBJ_MISS);
        return 0;
    };
    let Some(fd) = open_file(&x) else {
        bump(ctr::KOBJ_MISS);
        return 0;
    };
    let close = || {
        // SAFETY: our descriptor.
        unsafe { libc::close(fd) };
    };
    let Some((index, hgen)) = ring.pool_take(region) else {
        close();
        bump(ctr::IMAGE_LOCAL_NOPOOL);
        return 0;
    };
    let handle = ((index as u32) + 1) << 2;
    if !crate::obj::pending::add(
        index,
        hgen,
        g,
        crate::obj::layout::ty::SECTION,
        x.obj,
        crate::obj::still_reserved,
    ) {
        super::views::pool_return(ring, region, index, hgen);
        close();
        return 0;
    }
    let rec = super::views::Rec {
        op: super::views::OP_KOPEN,
        mapping: handle,
        base: slot as u64,
        size: x.obj,
        start: 0,
        access: g,
        pad: [hgen, attributes, x.publish, 0, 0, 0, 0],
    };
    if !super::views::push_create(ring, region, &rec) {
        crate::obj::pending::remove(index, hgen);
        super::views::pool_return(ring, region, index, hgen);
        close();
        return 0;
    }
    if !crate::obj::slots::add(
        index,
        hgen,
        fd,
        0,
        crate::obj::slots::info(FD_TYPE_FILE, g & 7, FILE_SYNCHRONOUS_IO_NONALERT),
    ) {
        close();
    }
    super::info::put(handle, &x.blob[..x.blob_len]);
    bump(ctr::KOBJ_LOCAL);
    // SAFETY: caller contract.
    unsafe { *out = handle };
    1
}

/// Verify mode: after the server opened `handle` (`blob`: its kept answer), compares what the
/// process would have answered.
///
/// # Safety
/// The pointers point to their lengths' readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_kobj_check(
    root: u32,
    name: *const u8,
    len: u32,
    attributes: u32,
    access: u32,
    handle: u32,
    blob: *const u8,
    blob_len: u32,
) {
    if super::vmm_sec_features() & super::SEC_KOBJ_LOCAL == 0 || name.is_null() || blob.is_null() {
        return;
    }
    // SAFETY: caller contract.
    let (name, blob) = unsafe {
        (
            core::slice::from_raw_parts(name, len as usize),
            core::slice::from_raw_parts(blob, blob_len as usize),
        )
    };
    let Some((_, x, g)) = lookup(root, name, attributes, access) else {
        return;
    };
    let e = crate::obj::live(handle);
    let file_ok = open_file(&x).map(|fd| {
        // SAFETY: our descriptor.
        unsafe { libc::close(fd) };
    });
    let same = &x.blob[..x.blob_len] == blob
        && file_ok.is_some()
        && e.is_some_and(|e| {
            e.obj == x.obj && e.access & !crate::obj::layout::ACCESS_RESERVED == g
        });
    if !same {
        let at = x.blob[..x.blob_len]
            .iter()
            .zip(blob)
            .position(|(a, b)| a != b)
            .unwrap_or(x.blob_len.min(blob.len()));
        crate::log::line(format_args!(
            "verify kobj: the process's open of a published section differs from the server's: \
             name {} blob {} (lengths {} / {}, first difference at {at}) file {} object {:#x} / {:?} \
             access {g:#x} / {:?}",
            crate::log::Utf16(name),
            x.blob[..x.blob_len] == *blob,
            x.blob_len,
            blob.len(),
            file_ok.is_some(),
            x.obj,
            e.map(|e| e.obj),
            e.map(|e| e.access & !crate::obj::layout::ACCESS_RESERVED),
        ));
    }
    super::vmm_sec_count(super::ctr::VERIFY as u32, same as i32);
    super::bump(if same {
        super::ctr::KOBJ_SAME
    } else {
        super::ctr::KOBJ_DIFF
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    fn utf16(s: &str) -> std::vec::Vec<u8> {
        s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect()
    }

    #[test]
    fn every_publication_and_withdrawal_counts() {
        let s = ENTRIES - 1;
        let p0 = vmm_kobj_publication(s as u32);
        let p1 = next_publication(s);
        assert_eq!(p1, p0.wrapping_add(1));
        assert_eq!(vmm_kobj_publication(s as u32), p1);
        assert_eq!(vmm_kobj_publication(ENTRIES as u32), 0, "out of range");
    }

    #[test]
    fn entries_round_trip_and_find() {
        let mut v = std::vec![0u64; SIZE / 8];
        let a = Area {
            base: v.as_mut_ptr().cast(),
        };
        a.format();
        let mut x = Entry {
            dir: 0x7000,
            obj: 0x9000,
            access: 0xf001f,
            mode: 0,
            publish: 3,
            dev: 1,
            ino: 2,
            name: [0; NAME_MAX],
            name_len: 0,
            path: [0; PATH_MAX],
            path_len: 4,
            blob: [7; BLOB_MAX],
            blob_len: 100,
        };
        let n = utf16("kernel32.dll");
        x.name[..n.len()].copy_from_slice(&n);
        x.name_len = n.len();
        x.path[..4].copy_from_slice(b"/a/b");
        a.write(5, Some(&x));
        assert!(
            a.find(0x7000, &utf16("KERNEL32.dll"), false).is_none(),
            "case-sensitive"
        );
        let (i, y) = a.find(0x7000, &utf16("KERNEL32.dll"), true).unwrap();
        assert_eq!((i, y.obj, y.access, y.blob_len), (5, 0x9000, 0xf001f, 100));
        assert_eq!(y.publish, 3, "the publication travels with the entry");
        assert!(a.find(0x7001, &n, true).is_none(), "another directory");
        a.write(5, None);
        assert!(a.find(0x7000, &n, true).is_none());
        // a writer in progress is never read
        a.write(6, Some(&x));
        a.a32(Area::e(6) + E_SEQ).store(9, Ordering::Relaxed);
        assert!(a.read(6).is_none());
    }

    #[test]
    fn access_granted_without_a_security_descriptor() {
        assert_eq!(granted(MAXIMUM_ALLOWED, 0xf001f), Some(0xf001f));
        assert_eq!(granted(4, 0xf001f), Some(4));
        assert_eq!(
            granted(0x8000_0000, 0xf001f),
            None,
            "generic access: the server maps it"
        );
        assert_eq!(granted(0, 0xf001f), None);
    }
}
