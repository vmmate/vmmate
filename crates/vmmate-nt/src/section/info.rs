// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.2: what a section handle names, kept in the process (docs/designs/k5-sections.md §3).
//!
//! A section's attributes, size and, for an image section, the image's header facts and file name
//! never change after the section is created (documented `NtQuerySection` behaviour: the
//! `SECTION_BASIC_INFORMATION` and `SECTION_IMAGE_INFORMATION` of a section are fixed by its
//! creation; NT has no way to resize a section other than `NtExtendSection`, which Wine does not
//! implement). The one field that is set later is the address the system chose for a dynamically
//! relocated image (`map_addr`, assigned once).
//!
//! So the answer of the server's `get_mapping_info` is kept per handle: keyed by the handle's
//! value and its K2 generation (a reused value is never answered with an old record), filled by
//! the creating or opening request (the server appends the answer to its reply) or by the first
//! `get_mapping_info`, dropped by `NtClose`. A lookup also checks the handle's granted access in
//! the K2 mirror exactly as the server would; anything unusual (no mirror entry, not a section,
//! too little access, a shared-sections image whose answer carries a new handle) asks the server.
//!
//! Records live in a lazily mapped arena (no malloc), one fixed-size slot per handle.

use super::{bump, ctr};
use crate::obj::layout::{ACCESS_RESERVED, REGION_ENTRIES, ty};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

/// The header the server puts before `get_mapping_info`'s variable data (struct vmm_sec_info in
/// vmmate_nt.h).
pub const MAGIC: u32 = u32::from_le_bytes(*b"MVSI");
pub const HEADER: usize = 32;
const H_MAGIC: usize = 0;
const H_FLAGS: usize = 4;
const H_SIZE: usize = 8;
const H_NAME_LEN: usize = 16;
const H_TOTAL: usize = 20;
const H_SHARED: usize = 24;
/// `pe_image_info.map_addr` within the image data (after `base`).
const IMAGE_MAP_ADDR: usize = 8;
/// `sizeof(struct pe_image_info)` (server/protocol.def; checked by the server side, which
/// sends it): the image data is at least this long.
pub const PE_IMAGE_INFO: usize = 96;

const SEC_IMAGE: u32 = 0x0100_0000;

/// Records: one per cached handle. A record holds the header and the image data (image info,
/// NT file name, export name); longer answers are not cached.
pub const REC_SIZE: usize = 1024;
const REC_DATA: usize = 8;
pub const MAX_DATA: usize = REC_SIZE - REC_DATA;
pub const RECORDS: usize = 4096;
const ARENA: usize = REC_SIZE * RECORDS;

/// A parsed header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub flags: u32,
    pub size: u64,
    pub name_len: u32,
    pub total: u32,
    pub shared: bool,
}

fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn rd64(b: &[u8], o: usize) -> u64 {
    rd32(b, o) as u64 | (rd32(b, o + 4) as u64) << 32
}

/// Checks an answer blob: header, then exactly `total` bytes of image data (0 for a non-image).
pub fn parse(blob: &[u8]) -> Option<Header> {
    if blob.len() < HEADER || rd32(blob, H_MAGIC) != MAGIC {
        return None;
    }
    let h = Header {
        flags: rd32(blob, H_FLAGS),
        size: rd64(blob, H_SIZE),
        name_len: rd32(blob, H_NAME_LEN),
        total: rd32(blob, H_TOTAL),
        shared: rd32(blob, H_SHARED) != 0,
    };
    let image = h.flags & SEC_IMAGE != 0;
    let total = h.total as usize;
    if blob.len() != HEADER + total
        || image != (total != 0)
        || image && (total < PE_IMAGE_INFO || h.name_len as usize > total - PE_IMAGE_INFO)
    {
        return None;
    }
    Some(h)
}

struct Store {
    lock: AtomicBool,
    arena: AtomicPtr<u8>,
    /// per handle index: record number + 1 (0: none)
    index: UnsafeCell<[u16; REGION_ENTRIES]>,
    /// free record numbers (a stack) and how many were ever handed out
    free: UnsafeCell<[u16; RECORDS]>,
    nfree: UnsafeCell<usize>,
    used: UnsafeCell<usize>,
}
// SAFETY: every access to the cells holds `lock`.
unsafe impl Sync for Store {}

static STORE: Store = Store {
    lock: AtomicBool::new(false),
    arena: AtomicPtr::new(core::ptr::null_mut()),
    index: UnsafeCell::new([0; REGION_ENTRIES]),
    free: UnsafeCell::new([0; RECORDS]),
    nfree: UnsafeCell::new(0),
    used: UnsafeCell::new(0),
};

/// Holds the store's spin lock with every signal blocked: NtClose and NtMapViewOfSection take it,
/// and both run inside system APCs that a suspend signal delivers to any thread, which would
/// otherwise spin for good on a lock it already holds. The field drops after
/// the release in `Drop` (fields drop after the struct's own `drop`).
struct Locked(
    #[allow(
        dead_code,
        reason = "held only for its Drop, which restores the signal mask"
    )]
    crate::sig::Blocked,
);
impl Locked {
    fn take() -> Locked {
        let signals = crate::sig::Blocked::new();
        while STORE
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Locked(signals)
    }
    #[allow(
        clippy::mut_from_ref,
        reason = "returns store state behind the spin lock, which `self` (Locked) holds"
    )]
    fn index(&self) -> &mut [u16; REGION_ENTRIES] {
        // SAFETY: the lock is held.
        unsafe { &mut *STORE.index.get() }
    }
    #[allow(
        clippy::mut_from_ref,
        reason = "returns store state behind the spin lock, which `self` (Locked) holds"
    )]
    fn rec(&self, n: usize) -> &mut [u8] {
        let a = STORE.arena.load(Ordering::Relaxed);
        // SAFETY: records are allocated only after the arena exists; n < RECORDS; the lock is
        // held, so nobody else touches the record.
        unsafe { core::slice::from_raw_parts_mut(a.add(n * REC_SIZE), REC_SIZE) }
    }
    fn alloc(&self) -> Option<usize> {
        // SAFETY: the lock is held.
        let (free, nfree, used) = unsafe {
            (
                &mut *STORE.free.get(),
                &mut *STORE.nfree.get(),
                &mut *STORE.used.get(),
            )
        };
        if *nfree > 0 {
            *nfree -= 1;
            return Some(free[*nfree] as usize);
        }
        if *used < RECORDS {
            *used += 1;
            return Some(*used - 1);
        }
        None
    }
    fn release(&self, n: usize) {
        // SAFETY: the lock is held.
        let (free, nfree) = unsafe { (&mut *STORE.free.get(), &mut *STORE.nfree.get()) };
        free[*nfree] = n as u16;
        *nfree += 1;
    }
    /// Drops handle index `i`'s record.
    fn drop_index(&self, i: usize) {
        let r = core::mem::take(&mut self.index()[i]);
        if r != 0 {
            self.release(r as usize - 1);
        }
    }
}
impl Drop for Locked {
    fn drop(&mut self) {
        STORE.lock.store(false, Ordering::Release);
    }
}

fn arena() -> bool {
    if !STORE.arena.load(Ordering::Acquire).is_null() {
        return true;
    }
    // SAFETY: an anonymous private mapping; pages are touched only as records are used.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            ARENA,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return false;
    }
    if STORE
        .arena
        .compare_exchange(
            core::ptr::null_mut(),
            p.cast(),
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        // SAFETY: our mapping, never published.
        unsafe { libc::munmap(p, ARENA) };
    }
    true
}

/// The live mirror entry of a section handle (None: ask the server).
fn section_entry(handle: u32) -> Option<(usize, u32, u32)> {
    let e = crate::obj::live(handle)?;
    if e.ty != ty::SECTION {
        return None;
    }
    let index = crate::obj::index_of(handle)?;
    Some((index, e.hgen, e.access & !ACCESS_RESERVED))
}

/// Keeps `blob` (header + image data) as the answer for `handle`. True when kept.
pub fn put(handle: u32, blob: &[u8]) -> bool {
    if blob.len() > MAX_DATA || parse(blob).is_none_or(|h| h.shared) {
        return false;
    }
    let Some((i, hgen, _)) = section_entry(handle) else {
        return false;
    };
    if !arena() {
        return false;
    }
    let l = Locked::take();
    l.drop_index(i);
    let Some(n) = l.alloc() else {
        return false;
    };
    let r = l.rec(n);
    r[0..4].copy_from_slice(&hgen.to_le_bytes());
    r[4..8].copy_from_slice(&(blob.len() as u32).to_le_bytes());
    r[REC_DATA..REC_DATA + blob.len()].copy_from_slice(blob);
    l.index()[i] = n as u16 + 1;
    true
}

/// Copies the answer for `handle` into `out` when the handle grants `access` (the server's own
/// check) and the record is for this generation of the value. Returns its length, or None.
pub fn get(handle: u32, access: u32, out: &mut [u8]) -> Option<usize> {
    let (i, hgen, granted) = section_entry(handle)?;
    if granted & access != access || STORE.arena.load(Ordering::Acquire).is_null() {
        return None;
    }
    let l = Locked::take();
    let r = l.index()[i];
    if r == 0 {
        drop(l);
        return received(handle, out);
    }
    let rec = l.rec(r as usize - 1);
    if rd32(rec, 0) != hgen {
        // the value was closed (outside this process's NtClose) and reused
        l.drop_index(i);
        drop(l);
        return received(handle, out);
    }
    let len = rd32(rec, 4) as usize;
    if len > out.len() {
        return None;
    }
    out[..len].copy_from_slice(&rec[REC_DATA..REC_DATA + len]);
    Some(len)
}

/// K5.6b: the answer the server published for the object `handle` names (a section another
/// process put into this one), kept for the handle when its mirror entry is the same before and
/// after the read (the handle holds the object, so the address names that very object).
fn received(handle: u32, out: &mut [u8]) -> Option<usize> {
    let e = crate::obj::live(handle)?;
    if e.ty != ty::SECTION {
        return None;
    }
    let blob = super::answers::lookup(e.obj)?;
    let again = crate::obj::live(handle)?;
    if (again.hgen, again.obj, again.ty) != (e.hgen, e.obj, e.ty) || out.len() < blob.len() {
        return None;
    }
    put(handle, &blob);
    out[..blob.len()].copy_from_slice(&blob);
    bump(ctr::RECV_HIT);
    Some(blob.len())
}

/// Forgets `handle`'s answer (its close).
pub fn forget(handle: u32) {
    let Some(i) = crate::obj::index_of(handle) else {
        return;
    };
    if i >= REGION_ENTRIES || STORE.arena.load(Ordering::Acquire).is_null() {
        return;
    }
    Locked::take().drop_index(i);
}

/// Records the map address the server assigned to `handle`'s image (get_image_map_address).
pub fn set_map_addr(handle: u32, addr: u64) {
    let Some((i, hgen, _)) = section_entry(handle) else {
        return;
    };
    if STORE.arena.load(Ordering::Acquire).is_null() {
        return;
    }
    let l = Locked::take();
    let r = l.index()[i];
    if r == 0 {
        return;
    }
    let rec = l.rec(r as usize - 1);
    let len = rd32(rec, 4) as usize;
    if rd32(rec, 0) != hgen || len < HEADER + PE_IMAGE_INFO {
        return;
    }
    let o = REC_DATA + HEADER + IMAGE_MAP_ADDR;
    rec[o..o + 8].copy_from_slice(&addr.to_le_bytes());
}

// ---------------------------------------------------------------- FFI (ntdll sync.c, virtual.c, server.c)

/// Keeps the answer `data` (an vmm_sec_info header + image data) for `handle`. 1: kept.
///
/// # Safety
/// `data` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_info_put(handle: u32, data: *const u8, len: u32) -> i32 {
    if super::vmm_sec_features() & super::SEC_INFO_CACHE == 0 || data.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let blob = unsafe { core::slice::from_raw_parts(data, len as usize) };
    let kept = put(handle, blob);
    if kept {
        bump(ctr::INFO_PUT);
    }
    kept as i32
}

/// The answer for `handle` checked for `access`, copied into `buf` (`cap` bytes). Returns its
/// length, or 0: ask the server.
///
/// # Safety
/// `buf` points to `cap` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_info_get(handle: u32, access: u32, buf: *mut u8, cap: u32) -> u32 {
    if super::vmm_sec_features() & super::SEC_INFO_CACHE == 0 || buf.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let out = unsafe { core::slice::from_raw_parts_mut(buf, cap as usize) };
    match get(handle, access, out) {
        Some(n) => {
            bump(ctr::INFO_HIT);
            n as u32
        }
        None => {
            bump(ctr::INFO_MISS);
            0
        }
    }
}

/// NtClose of `handle` (any type): its answer goes.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_info_forget(handle: u32) {
    forget(handle);
}

/// get_image_map_address answered `addr` for `handle`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_info_set_map_addr(handle: u32, addr: u64) {
    set_map_addr(handle, addr);
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn blob(flags: u32, size: u64, image: &[u8], name_len: u32, shared: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&MAGIC.to_le_bytes());
        b.extend_from_slice(&flags.to_le_bytes());
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&name_len.to_le_bytes());
        b.extend_from_slice(&(image.len() as u32).to_le_bytes());
        b.extend_from_slice(&shared.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(image);
        b
    }

    #[test]
    fn parse_checks_the_shape() {
        let img = [7u8; PE_IMAGE_INFO + 20];
        assert!(parse(&blob(SEC_IMAGE | 0x80_0000, 0x5000, &img, 16, 0)).is_some());
        assert!(
            parse(&blob(0x800_0000, 1 << 20, &[], 0, 0)).is_some(),
            "SEC_COMMIT, no image data"
        );
        assert!(
            parse(&blob(0x800_0000, 1 << 20, &img, 0, 0)).is_none(),
            "image data on a non-image"
        );
        assert!(
            parse(&blob(SEC_IMAGE, 0x5000, &[], 0, 0)).is_none(),
            "an image without data"
        );
        assert!(
            parse(&blob(SEC_IMAGE, 0x5000, &img, 21, 0)).is_none(),
            "name longer than the data"
        );
        let mut b = blob(SEC_IMAGE, 0x5000, &img, 16, 0);
        b.pop();
        assert!(parse(&b).is_none(), "truncated");
        b = blob(SEC_IMAGE, 0x5000, &img, 16, 0);
        b[0] ^= 1;
        assert!(parse(&b).is_none(), "magic");
    }
}
