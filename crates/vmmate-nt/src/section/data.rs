// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.6a: unnamed read-only data sections of files created in the process
//! (docs/designs/k5-sections.md §20).
//!
//! `NtCreateSection(SEC_COMMIT, PAGE_READONLY, file)` (`CreateFileMapping(file, PAGE_READONLY)`;
//! Firefox maps every font file this way, ~5.5 k per start) makes a section whose answer is the
//! file's size and nothing else. It is made like K5.4e's image sections (`super::local`): a handle
//! index from the server's pool, the answer kept with the handle, the file's descriptor cached for
//! the section, an op 4 record the server applies before it handles any request.
//!
//! **Truncation (Windows' rule: a mapped file cannot be shrunk).** The server refuses a truncating
//! open (`STATUS_USER_MAPPED_FILE`), a smaller end of file (the same) and a delete disposition
//! (`STATUS_CANNOT_DELETE`) once the section exists. A section made here exists for the server
//! only when the record is applied, so a truncation in between must be excluded:
//! 1. **server requests**: the record is queued with the size the process read (the server makes
//!    the section with exactly that size). Then the process waits for the request handler that
//!    may have been running when it queued (K4.6's request epoch, `share::Area::fence_req`) and
//!    reads the size again: every later handler applies the record first (and refuses the
//!    truncation); a truncation by an earlier one shows as a smaller size, and the section is
//!    withdrawn (a queued close; the request path decides).
//! 2. **K4.3's truncating opens made in a process** (`file::open`, `FILE_OVERWRITE*`): they
//!    truncate after their decision, holding a write open from their registration on (in the
//!    pending counts, then in the server's summary). After the fence there must be no writer of
//!    the inode in either place, else the section is withdrawn; a later overwrite sees this
//!    process's read open (or, once the record and the queued close of the file are applied, the
//!    section's mapping access) and takes the request path. In between, the section counts as a
//!    pending mapping in the K4 files area (`share::Pend`'s `n[MAP]`), added before the writer
//!    check after the fence and taken back by the server when it applies the record: an
//!    overwrite registered after that check sees it (review of K5.6, F1).
//!
//! A writer of the file at the first look takes the request path at once (the summary may count
//! one that no longer truncates, but read-only data with writers is rare). Programs outside the
//! environment that truncate the file are not seen here, as they are not by the server.

use super::{bump, ctr};
use crate::file::share::{self, Deadline, Srv};
use crate::obj::{self, layout::ty, slots};

pub const SEC_COMMIT: u32 = 0x0800_0000;
const SEC_FILE: u32 = 0x0080_0000;
const FILE_READ_DATA: u32 = 1;
const FD_TYPE_FILE: u32 = 1;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
/// Access through which the file handle itself could write (data, append, generic write/all,
/// maximum allowed).
const OWN_WRITE_ACCESS: u32 = 0x2 | 0x4 | 0x4000_0000 | 0x1000_0000 | 0x0200_0000;
/// The op 4 record's flag word (`pad[2]`): bit 1 = a data section (bit 0 is the image's ASLR).
pub const CREATE_DATA: u32 = 2;
/// How long the process waits for the request handler that was running when it queued.
const FENCE_MS: u64 = 50;

/// `get_mapping_info`'s answer for a data section of `size` bytes of a file: the header only.
pub fn build_blob(size: u64, out: &mut [u8]) -> Option<usize> {
    let len = super::info::HEADER;
    if out.len() < len {
        return None;
    }
    let o = &mut out[..len];
    o.fill(0);
    o[0..4].copy_from_slice(&super::info::MAGIC.to_le_bytes());
    o[4..8].copy_from_slice(&SEC_FILE.to_le_bytes());
    o[8..16].copy_from_slice(&size.to_le_bytes());
    Some(len)
}

/// Whether the inode has a writer: an open with write access the server counts, or one queued by
/// a process and not applied yet.
pub fn has_writer(srv: Srv, pend: share::Pend) -> bool {
    srv.access & share::WRITE_ACCESS != 0 || pend.n[1] != 0
}

/// The file's (device, inode, size) when it is a plain file.
fn stat(fd: i32) -> Option<(u64, u64, u64)> {
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut st) } != 0 || st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return None;
    }
    Some((st.st_dev as u64, st.st_ino, st.st_size as u64))
}

/// Whether the inode has no writer now (None: no consistent view of the server's summary).
fn no_writer(a: &share::Area, dev: u64, ino: u64) -> Option<bool> {
    if a.broken() {
        return None;
    }
    let srv = a.srv_get(dev, ino)?;
    Some(!has_writer(srv, a.pend_get(share::pend_key(dev, ino))))
}

/// `NtCreateSection(SEC_COMMIT, file)` with no size, name, root, security descriptor or
/// inheritance, of `file` (its cached descriptor `fd`) with section `access` and `file_access`
/// (`FILE_READ_DATA`: a read-only protection). 1: created, `*out` is the handle; 0: take the
/// request path (nothing changed); -1: take the request path after closing `*out` through the
/// server (a withdrawn section whose close could not be queued).
///
/// # Safety
/// `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_data_local(
    file: u32,
    fd: i32,
    access: u32,
    file_access: u32,
    out: *mut u32,
) -> i32 {
    let f = super::vmm_sec_features();
    if f & super::SEC_DATA_LOCAL == 0
        || f & super::SEC_VERIFY != 0
        || access & 0xff00_0000 != 0
        || file_access != FILE_READ_DATA
    {
        return 0;
    }
    let Some(e) = obj::live(file) else {
        return 0;
    };
    if e.ty != ty::FILE || e.access & FILE_READ_DATA == 0 || e.access & OWN_WRITE_ACCESS != 0 {
        bump(ctr::DATA_LOCAL_NOFILE);
        return 0;
    }
    let Some((ring, region)) = super::views::client_ring() else {
        bump(ctr::DATA_LOCAL_OTHER);
        return 0;
    };
    let Some(a) = crate::file::open::area() else {
        bump(ctr::DATA_LOCAL_OTHER);
        return 0;
    };
    let Some((dev, ino, size)) = stat(fd) else {
        bump(ctr::DATA_LOCAL_NOFILE);
        return 0;
    };
    // an empty file is the server's error (STATUS_MAPPED_FILE_SIZE_ZERO)
    if size == 0 {
        bump(ctr::DATA_LOCAL_NOFILE);
        return 0;
    }
    if no_writer(&a, dev, ino) != Some(true) {
        bump(ctr::DATA_LOCAL_WRITER);
        return 0;
    }
    let mut blob = [0u8; super::info::HEADER];
    let Some(len) = build_blob(size, &mut blob) else {
        return 0;
    };
    let blob = &blob[..len];

    // from taking the pool cell to the decision with signals blocked: a thread stopped or ended in
    // between would leave a reserved handle behind (the waits are bounded)
    let guard = crate::sig::Blocked::new();
    let Some((index, hgen)) = ring.pool_take(region) else {
        drop(guard);
        bump(ctr::DATA_LOCAL_NOPOOL);
        return 0;
    };
    let handle = ((index as u32) + 1) << 2;
    if !obj::pending::add(index, hgen, access, ty::SECTION, 0, obj::still_reserved) {
        super::views::pool_return(ring, region, index, hgen);
        drop(guard);
        return 0;
    }
    // the mapping counts as pending for K4.3's truncating opens from before the last writer check
    // until the server applied the record (it takes the count back then, also when it drops the
    // record): an overwrite registers, then reads the mappings; this adds, then reads the writers
    // (both sequentially consistent), so one of the two sees the other
    let Some((pend, _)) = a.pend_add(share::pend_key(dev, ino), share::Pend::map_contrib()) else {
        obj::pending::remove(index, hgen);
        super::views::pool_return(ring, region, index, hgen);
        drop(guard);
        bump(ctr::DATA_LOCAL_OTHER);
        return 0;
    };
    let fp = super::local::fingerprint(blob);
    let rec = super::views::Rec {
        op: super::views::OP_CREATE,
        mapping: handle,
        base: 0,
        size,
        // the pending mapping's entry + 1 (the server's `vmm_sec_data_applied`)
        start: pend as u64 + 1,
        access,
        pad: [
            file,
            hgen,
            CREATE_DATA,
            file_access,
            fp as u32,
            (ino >> 32) as u32,
            ino as u32,
        ],
    };
    if !super::views::push_create(ring, region, &rec) {
        a.pend_sub(pend, share::Pend::map_contrib());
        obj::pending::remove(index, hgen);
        super::views::pool_return(ring, region, index, hgen);
        drop(guard);
        bump(ctr::DATA_LOCAL_OTHER);
        return 0;
    }
    // (1) and (2) of the module comment: after the handler that may have run at the queuing, the
    // size is the one queued and no writer exists
    let deadline = Deadline::after_ms(FENCE_MS);
    let keep = a.fence_req(deadline)
        && stat(fd).is_some_and(|(d, i, s)| (d, i, s) == (dev, ino, size))
        && no_writer(&a, dev, ino) == Some(true);
    if !keep {
        bump(ctr::DATA_LOCAL_WITHDRAWN);
        obj::pending::remove(index, hgen);
        let queued = |r: Option<bool>| {
            if r == Some(true) {
                crate::obj::ring_bell_now();
            }
            r.is_some()
        };
        let mut ok = queued(crate::obj::mirror::enqueue(index, hgen));
        if !ok {
            // the close queue is full: let the server drain it, then queue again
            crate::obj::ring_bell_now();
            ok = crate::file::open::own_closes_applied(Deadline::after_ms(FENCE_MS))
                && queued(crate::obj::mirror::enqueue(index, hgen));
        }
        drop(guard);
        if ok {
            return 0;
        }
        // SAFETY: caller contract.
        unsafe { *out = handle };
        return -1;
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
    drop(guard);
    bump(ctr::DATA_LOCAL);
    // SAFETY: caller contract.
    unsafe { *out = handle };
    1
}

/// wineserver: a data section record (`VMM_VIEW_CREATE_DATA`) was applied, made or not: the
/// pending mapping its process counted (`start`) goes back. Called after `create_mapping`, whose
/// mapping descriptor is in the inode's published summary by then.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_data_applied(start: u64) {
    crate::file::open::server_data_map_done(start);
}

/// Whether an op 4 record is a data section's.
pub fn is_data_rec(rec: &super::views::Rec) -> bool {
    rec.pad[2] & CREATE_DATA != 0
}

/// Verify mode: after the server created a data section of the file open as `fd` and answered
/// `server` (its kept answer), compares the answer the process would have built.
///
/// # Safety
/// `server` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_data_check(fd: i32, server: *const u8, len: u32) {
    if super::vmm_sec_features() & super::SEC_DATA_LOCAL == 0 || server.is_null() {
        return;
    }
    // SAFETY: caller contract.
    let server = unsafe { core::slice::from_raw_parts(server, len as usize) };
    let Some((_, _, size)) = stat(fd) else {
        return;
    };
    if size == 0 {
        return;
    }
    let mut blob = [0u8; super::info::HEADER];
    let Some(n) = build_blob(size, &mut blob) else {
        return;
    };
    let same = &blob[..n] == server;
    if !same {
        static LOGGED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if LOGGED.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
            crate::log::line(format_args!(
                "verify data section: the process's answer differs from the server's (lengths {n} / {}, size {size})",
                server.len()
            ));
        }
    }
    super::vmm_sec_count(ctr::VERIFY as u32, same as i32);
    bump(if same {
        ctr::DATA_BLOB_SAME
    } else {
        ctr::DATA_BLOB_DIFF
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_blob_has_the_servers_shape() {
        let mut out = [0u8; 64];
        let n = build_blob(0x0001_2345_6789, &mut out).unwrap();
        let h = super::super::info::parse(&out[..n]).unwrap();
        assert_eq!(h.flags, SEC_FILE);
        assert_eq!((h.size, h.name_len, h.total), (0x0001_2345_6789, 0, 0));
        assert!(!h.shared);
        assert!(build_blob(1, &mut [0u8; 8]).is_none());
    }

    #[test]
    fn writers_are_counted_from_both_places() {
        let none = share::Pend::default();
        assert!(!has_writer(Srv::NONE, none));
        let reader = Srv {
            access: share::READ_ACCESS | share::MAPPING_ACCESS,
            share: 3,
            open: true,
            unlink: false,
        };
        assert!(
            !has_writer(reader, none),
            "readers and mappings do not truncate"
        );
        let writer = Srv {
            access: share::FILE_WRITE_DATA,
            ..reader
        };
        assert!(has_writer(writer, none));
        let mut pend = share::Pend::default();
        pend.n[1] = 1;
        assert!(
            has_writer(Srv::NONE, pend),
            "a queued overwrite holds a write open"
        );
        pend.n = [1, 0, 0, 0, 0, 0, 0];
        assert!(!has_writer(Srv::NONE, pend));
        pend.n[share::MAP] = 1;
        assert!(
            !has_writer(Srv::NONE, pend),
            "a pending mapping is not a writer"
        );
    }
}
