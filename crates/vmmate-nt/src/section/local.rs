// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.4d/e: unnamed image sections created in the process (docs/designs/k5-sections.md §10).
//!
//! `NtCreateSection(SEC_IMAGE, file)` makes a section object whose facts are fixed by the file: its
//! image header (`super::image`), its NT name (the name the file was opened by, or the name of an
//! earlier open that mapped the same file and is still mapped), its map address (one per file,
//! `super::images`). When the process can establish every one of them itself, it creates the
//! section without a round trip:
//! - **the file cannot change** (K5.4d): the file handle was opened by this process with data
//!   access and a share mode without `FILE_SHARE_WRITE`, so no other open can write it or map it
//!   writable while that handle is open, and the handle is open until the server has the section
//!   (its close is applied after the creation, both being queued in order);
//! - **the name** is the one this process opened the file by (kept for the last opens), and no
//!   other mapping of the file carries another one (the image table holds the name's hash);
//! - **the image** is one the server maps (the parser accepts only what it does) and has no shared
//!   writable sections (those get a shared copy from the server);
//! - **the handle** is an index the server reserved for this process (K5.4b's pool), at the
//!   generation it published, and the creation is queued in the process's view ring (K5.3b) so the
//!   server makes the object there before it handles any request;
//! - **the answer** `get_mapping_info` would give is built here and kept with the handle (K5.2),
//!   and the section's descriptor is the file's (the same open file, as the server's own would be).
//!
//! The server re-creates the section from the file when it applies the record and compares its
//! own answer with the process's (a fingerprint of the kept answer); a difference is counted and
//! logged by the server. Anything else (a named section, a security descriptor, inheritance, a
//! size, generic access, a debugger, a parser reject, a full pool or ring) takes the request path.

use super::image::{self, PeImageInfo};
use super::info::HEADER;
use super::{bump, ctr};
use crate::obj::{self, layout::ty, slots};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const SEC_FILE: u32 = 0x0080_0000;
const SEC_IMAGE: u32 = 0x0100_0000;
const IMAGE_FILE_DLL: u16 = 0x2000;
const FD_TYPE_FILE: u32 = 1;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
const FILE_READ_DATA: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;

// ---------------------------------------------------------------- K5.4d: the opens

/// Access that takes part in the server's sharing check (data, execute, delete; generic rights
/// map to them for files).
const SHARING_ACCESS: u32 = 0x1 | 0x2 | 0x4 | 0x20 | 0x0001_0000 | 0xf000_0000;

/// Access that lets the handle itself write the file (or may: generic and maximum access).
const OWN_WRITE_ACCESS: u32 = 0x2 | 0x4 | 0x4000_0000 | 0x1000_0000 | 0x0200_0000;

/// Whether an open with `access` and `sharing` excludes every writer while it is open: no other
/// open may write (data, execute or delete access and no write sharing, so the server refuses any
/// writer before and after it) and neither may this one.
pub fn excludes_writers(access: u32, sharing: u32) -> bool {
    access & SHARING_ACCESS != 0
        && sharing & FILE_SHARE_WRITE == 0
        && access & OWN_WRITE_ACCESS == 0
}

/// NT names of the files this process opened last, keyed by handle index and generation.
const NAMES: usize = 16;
/// Longest name kept (bytes of UTF-16): longer names take the request path.
pub const NAME_MAX: usize = 768;

struct Names {
    lock: AtomicBool,
    next: AtomicUsize,
    keys: [AtomicU64; NAMES],
    lens: [AtomicUsize; NAMES],
    bufs: core::cell::UnsafeCell<[[u8; NAME_MAX]; NAMES]>,
}
// SAFETY: the buffers are written and read with `lock` held.
unsafe impl Sync for Names {}

static OPENED: Names = Names {
    lock: AtomicBool::new(false),
    next: AtomicUsize::new(0),
    keys: [const { AtomicU64::new(0) }; NAMES],
    lens: [const { AtomicUsize::new(0) }; NAMES],
    bufs: core::cell::UnsafeCell::new([[0; NAME_MAX]; NAMES]),
};

fn names_locked<R>(f: impl FnOnce(&mut [[u8; NAME_MAX]; NAMES]) -> R) -> R {
    // every signal blocked: a thread suspended while it holds the lock would stall its suspender
    let _signals = crate::sig::Blocked::new();
    while OPENED
        .lock
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: the lock is held.
    let r = f(unsafe { &mut *OPENED.bufs.get() });
    OPENED.lock.store(false, Ordering::Release);
    r
}

fn name_key(index: usize, hgen: u32) -> u64 {
    ((index as u64 + 1) << 32) | hgen as u64
}

/// Keeps `name` as the NT name of handle `(index, hgen)`.
pub fn note_name(index: usize, hgen: u32, name: &[u8]) {
    if name.len() > NAME_MAX || hgen == 0 {
        return;
    }
    // the caller's buffer is copied before the lock: a fault reading it must not happen while every
    // signal is blocked (the process would die instead of raising the exception)
    let mut copy = [0u8; NAME_MAX];
    copy[..name.len()].copy_from_slice(name);
    let name = &copy[..name.len()];
    names_locked(|bufs| {
        let i = OPENED.next.fetch_add(1, Ordering::Relaxed) % NAMES;
        bufs[i][..name.len()].copy_from_slice(name);
        OPENED.lens[i].store(name.len(), Ordering::Relaxed);
        OPENED.keys[i].store(name_key(index, hgen), Ordering::Relaxed);
    });
}

/// Copies the NT name kept for `(index, hgen)` into `out`; its length, or None.
pub fn name_of(index: usize, hgen: u32, out: &mut [u8]) -> Option<usize> {
    let k = name_key(index, hgen);
    names_locked(|bufs| {
        let i = OPENED
            .keys
            .iter()
            .position(|x| x.load(Ordering::Relaxed) == k)?;
        let n = OPENED.lens[i].load(Ordering::Relaxed);
        if n > out.len() {
            return None;
        }
        out[..n].copy_from_slice(&bufs[i][..n]);
        Some(n)
    })
}

/// ntdll's `open_unix_file` opened `handle` with `access` and `sharing` by the NT name `name`
/// (`len` bytes of UTF-16; NULL when it was relative to a root directory): K5.4d marks the cached
/// descriptor when the open excludes writers, and K5.4e keeps the name for a section of it.
///
/// # Safety
/// `name` is NULL or points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_file_opened(
    handle: u32,
    access: u32,
    sharing: u32,
    name: *const u8,
    len: u32,
) {
    let f = super::vmm_sec_features();
    if f & super::SEC_IMAGE_LOCAL == 0 {
        return;
    }
    let (Some(index), Some(e)) = (obj::index_of(handle), obj::live(handle)) else {
        return;
    };
    if excludes_writers(access, sharing) {
        obj::vmm_nt_fd_mark(handle, 8, 0);
    }
    if !name.is_null() {
        // SAFETY: caller contract.
        note_name(index, e.hgen, unsafe {
            core::slice::from_raw_parts(name, len as usize)
        });
    }
}

// ---------------------------------------------------------------- the answer

/// FNV-1a over the kept answer: what the server compares its own answer with.
pub fn fingerprint(blob: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in blob {
        h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// `get_mapping_info`'s answer for an image section (struct vmm_sec_info + pe_image_info + NT
/// name + export name) into `out`; its length, or None when it does not fit.
pub fn build_blob(info: &PeImageInfo, name: &[u8], exp: &[u8], out: &mut [u8]) -> Option<usize> {
    let total = core::mem::size_of::<PeImageInfo>() + name.len() + exp.len();
    let len = HEADER + total;
    if len > out.len() || len > super::info::MAX_DATA {
        return None;
    }
    let o = &mut out[..len];
    o.fill(0);
    o[0..4].copy_from_slice(&super::info::MAGIC.to_le_bytes());
    o[4..8].copy_from_slice(&(SEC_FILE | SEC_IMAGE).to_le_bytes());
    o[8..16].copy_from_slice(&(info.map_size as u64).to_le_bytes());
    o[16..20].copy_from_slice(&(name.len() as u32).to_le_bytes());
    o[20..24].copy_from_slice(&(total as u32).to_le_bytes());
    // SAFETY: PeImageInfo is plain old data of exactly this size.
    let raw: [u8; 96] = unsafe { core::mem::transmute(*info) };
    o[HEADER..HEADER + 96].copy_from_slice(&raw);
    o[HEADER + 96..HEADER + 96 + name.len()].copy_from_slice(name);
    o[HEADER + 96 + name.len()..].copy_from_slice(exp);
    Some(len)
}

/// What the process knows of an image file to create a section of it.
struct Facts {
    parsed: image::Parsed,
    dev: u64,
    ino: u64,
    name: [u8; NAME_MAX],
    name_len: usize,
    /// (wide table, span) when the section gets a map address assigned at creation
    need: Option<(bool, u64)>,
}

/// The facts of the file behind `file` (open as `fd`), or None (the request path).
fn facts(file: u32, fd: i32, file_access: u32, aslr: bool) -> Option<Facts> {
    let index = obj::index_of(file)?;
    let e = obj::live(file)?;
    if e.ty != ty::FILE
        || (file_access & FILE_READ_DATA != 0 && e.access & FILE_READ_DATA == 0)
        || slots::info_flags(index, Some(e.hgen)) & slots::ST_NOWRITERS == 0
    {
        return None;
    }
    let mut name = [0u8; NAME_MAX];
    let name_len = name_of(index, e.hgen, &mut name)?;
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut st) } != 0 || st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return None;
    }
    let mut read = |off: u64, buf: &mut [u8]| -> usize {
        // SAFETY: pread into the caller's buffer.
        let r = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), off as libc::off_t) };
        if r < 0 { 0 } else { r as usize }
    };
    let parsed = match image::parse_image(&mut read, st.st_size as u64) {
        Ok(p) if !p.shared => p,
        _ => {
            bump(ctr::IMAGE_LOCAL_REJECT);
            return None;
        }
    };
    let i = &parsed.info;
    let need = (aslr
        && i.image_charact & IMAGE_FILE_DLL != 0
        && i.image_flags & image::IMAGE_FLAGS_DYNAMICALLY_RELOCATED != 0)
        .then(|| (i.base >> 32 != 0, super::images::span(i.map_size as u64)));
    Some(Facts {
        parsed,
        dev: st.st_dev as u64,
        ino: st.st_ino,
        name,
        name_len,
        need,
    })
}

// ---------------------------------------------------------------- K5.4e

/// `NtCreateSection(SEC_IMAGE)` of `file` (its cached descriptor `fd`) with section `access`,
/// `file_access` (what the server would check on the file handle) and `protect`; `aslr` when the
/// process's version asks for map addresses (Vista on). 1: created, `*out` is the handle; 0: take
/// the request path (nothing changed).
///
/// # Safety
/// `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_image_local(
    file: u32,
    fd: i32,
    access: u32,
    file_access: u32,
    _protect: u32,
    aslr: i32,
    out: *mut u32,
) -> i32 {
    let f = super::vmm_sec_features();
    if f & super::SEC_IMAGE_LOCAL == 0 || f & super::SEC_VERIFY != 0 || access & 0xff00_0000 != 0 {
        return 0;
    }
    let Some((ring, region)) = super::views::client_ring() else {
        bump(ctr::IMAGE_LOCAL_EARLY);
        return 0;
    };
    let Some(area) = super::images::client_area() else {
        bump(ctr::IMAGE_LOCAL_OTHER);
        return 0;
    };
    let Some(mut k) = facts(file, fd, file_access, aslr != 0) else {
        bump(ctr::IMAGE_LOCAL_NOFILE);
        return 0;
    };
    let name = &k.name[..k.name_len];
    let hash = super::images::name_hash(name);
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() } as u32;
    let Some(Some((slot, addr, _))) = super::images::client_locked(&area, |h| {
        area.client_create(h, k.dev, k.ino, hash, k.need, pid)
    }) else {
        bump(ctr::IMAGE_LOCAL_OTHER);
        return 0;
    };
    let undo = |area: &super::images::Area| {
        super::images::client_locked(area, |h| area.client_undo(h, slot, pid));
    };
    k.parsed.info.map_addr = addr;
    let mut blob = [0u8; super::info::MAX_DATA];
    let Some(len) = build_blob(
        &k.parsed.info,
        name,
        &k.parsed.exp[..k.parsed.exp_len],
        &mut blob,
    ) else {
        undo(&area);
        return 0;
    };
    let blob = &blob[..len];
    let Some((index, hgen)) = ring.pool_take(region) else {
        undo(&area);
        bump(ctr::IMAGE_LOCAL_NOPOOL);
        return 0;
    };
    let handle = ((index as u32) + 1) << 2;
    if !obj::pending::add(index, hgen, access, ty::SECTION, 0, obj::still_reserved) {
        super::views::pool_return(ring, region, index, hgen);
        undo(&area);
        return 0;
    }
    let fp = fingerprint(blob);
    let rec = super::views::Rec {
        op: super::views::OP_CREATE,
        mapping: handle,
        base: addr,
        size: k.parsed.info.map_size as u64,
        // the image slot and this process (its pending count there)
        start: slot as u64 | (pid as u64) << 32,
        access,
        pad: [
            file,
            hgen,
            (aslr != 0) as u32,
            file_access,
            fp as u32,
            (k.ino >> 32) as u32,
            k.ino as u32,
        ],
    };
    if !super::views::push_create(ring, region, &rec) {
        obj::pending::remove(index, hgen);
        super::views::pool_return(ring, region, index, hgen);
        undo(&area);
        bump(ctr::IMAGE_LOCAL_OTHER);
        return 0;
    }
    // the section's descriptor: the file's open file, as the server's own would be
    // SAFETY: duplicating a descriptor the caller holds.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup >= 0
        && !slots::add(
            index,
            hgen,
            dup,
            0,
            slots::info(FD_TYPE_FILE, access & 7, FILE_SYNCHRONOUS_IO_NONALERT),
        )
    {
        // SAFETY: our own duplicate.
        unsafe { libc::close(dup) };
    }
    super::info::put(handle, blob);
    bump(ctr::IMAGE_LOCAL);
    // SAFETY: caller contract.
    unsafe { *out = handle };
    1
}

/// Verify mode: after the server created a section of `file` (open as `fd`) and answered `server`
/// (its kept answer), compares the answer the process would have built. The map address is
/// compared when the process could have known it without assigning one.
///
/// # Safety
/// `server` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_image_check(
    file: u32,
    fd: i32,
    file_access: u32,
    aslr: i32,
    server: *const u8,
    len: u32,
) {
    if super::vmm_sec_features() & super::SEC_IMAGE_LOCAL == 0 || server.is_null() {
        return;
    }
    // SAFETY: caller contract.
    let server = unsafe { core::slice::from_raw_parts(server, len as usize) };
    let Some(area) = super::images::client_area() else {
        return;
    };
    let Some(mut k) = facts(file, fd, file_access, aslr != 0) else {
        return;
    };
    let name = &k.name[..k.name_len];
    let hash = super::images::name_hash(name);
    // the server already made its descriptor: the table names its address (or another name)
    let Some(Some(addr)) =
        super::images::client_locked(&area, |h| area.client_peek(h, k.dev, k.ino, hash))
    else {
        return;
    };
    k.parsed.info.map_addr = addr;
    let mut blob = [0u8; super::info::MAX_DATA];
    let Some(n) = build_blob(
        &k.parsed.info,
        name,
        &k.parsed.exp[..k.parsed.exp_len],
        &mut blob,
    ) else {
        return;
    };
    let same = &blob[..n] == server;
    if !same {
        static LOGGED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
            let at = blob[..n]
                .iter()
                .zip(server)
                .position(|(a, b)| a != b)
                .unwrap_or(n.min(server.len()));
            crate::log::line(format_args!(
                "verify image section: the process's answer differs from the server's at byte {at} \
                 (lengths {n} / {}; map address {addr:#x})",
                server.len()
            ));
        }
    }
    super::vmm_sec_count(ctr::VERIFY as u32, same as i32);
    bump(if same {
        ctr::IMAGE_BLOB_SAME
    } else {
        ctr::IMAGE_BLOB_DIFF
    });
}

/// The server's side of the comparison: the fingerprint of its own kept answer `blob`.
///
/// # Safety
/// `blob` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_blob_fingerprint(blob: *const u8, len: u32) -> u64 {
    if blob.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    fingerprint(unsafe { core::slice::from_raw_parts(blob, len as usize) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writers_are_excluded_by_data_access_without_write_sharing() {
        const GENERIC_READ: u32 = 0x8000_0000;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const READ_ATTRIBUTES: u32 = 0x80;
        // the loader's open
        assert!(excludes_writers(GENERIC_READ | SYNCHRONIZE, 1 | 4));
        assert!(excludes_writers(FILE_READ_DATA, 1));
        // write sharing allows writers; attribute-only access does not take part in sharing
        assert!(!excludes_writers(GENERIC_READ, 1 | 2 | 4));
        // the handle itself may write: its own writes change the image under a section
        assert!(!excludes_writers(GENERIC_READ | 0x4000_0000, 1));
        assert!(!excludes_writers(FILE_READ_DATA | 2, 1 | 4));
        assert!(!excludes_writers(FILE_READ_DATA | 4, 1));
        assert!(!excludes_writers(0x1000_0000, 1), "generic all");
        assert!(!excludes_writers(0x0200_0000, 1), "maximum allowed");
        assert!(!excludes_writers(READ_ATTRIBUTES | SYNCHRONIZE, 0));
    }

    #[test]
    fn names_are_kept_per_handle_generation() {
        note_name(10, 3, b"a\0b\0");
        note_name(11, 1, b"c\0");
        let mut out = [0u8; 16];
        assert_eq!(name_of(10, 3, &mut out), Some(4));
        assert_eq!(&out[..4], b"a\0b\0");
        assert_eq!(name_of(10, 4, &mut out), None);
        for i in 0..NAMES {
            note_name(100 + i, 1, b"x\0");
        }
        assert_eq!(name_of(10, 3, &mut out), None, "the oldest go first");
        assert_eq!(name_of(100 + NAMES - 1, 1, &mut out), Some(2));
    }

    #[test]
    fn the_blob_has_the_servers_shape() {
        let info = PeImageInfo {
            map_size: 0x5000,
            map_addr: 0x7000_0000,
            ..Default::default()
        };
        let mut out = [0u8; 1024];
        let n = build_blob(&info, b"n\0", b"x.dll", &mut out).unwrap();
        let h = super::super::info::parse(&out[..n]).unwrap();
        assert_eq!(h.flags, SEC_FILE | SEC_IMAGE);
        assert_eq!((h.size, h.name_len, h.total), (0x5000, 2, 96 + 2 + 5));
        assert!(!h.shared);
        assert_eq!(&out[n - 5..n], b"x.dll");
        assert!(
            build_blob(&info, &[0; 900], b"", &mut out).is_none(),
            "too long to keep"
        );
        assert_ne!(fingerprint(&out[..n]), fingerprint(&out[..n - 1]));
    }
}
