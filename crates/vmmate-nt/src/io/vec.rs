// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! `NtReadFileScatter` / `NtWriteFileGather` with one `preadv` / `pwritev` per up to 64 pages
//! (engine patch arm64ec/0076; on by default, `VMMATE_NT_OFF=io_vec` restores Wine's loop).
//!
//! ReadFileScatter and WriteFileGather (unbuffered page-sized segments: ESE, SQL-style databases,
//! some streaming engines) did one `pread` / `pwrite` per page in Wine, about 1-2 µs of system
//! call per 4 KiB. With an explicit offset file.c now hands the whole transfer here. A short
//! transfer continues where it stopped, also inside a page; a read stops at the end of the file,
//! a write that moves nothing reports a full disk (Wine's answers). The file-pointer path stays
//! Wine's.
//!
//! Reads go through file.c's `virtual_locked_preadv` (the x86 emulator is told first, and an
//! EFAULT on a write-watched or guarded buffer is retried under the virtual mutex): the callback
//! returns the byte count or `-errno`. Writes call `pwritev` directly, as Wine's loop called
//! `pwrite`.

use crate::file::{FILE_IO_VEC, vmm_nt_file_features};

/// The transfer is not served here (`io_vec` off): file.c runs Wine's loop.
pub const NOT_TAKEN: u32 = 0xFFFF_FFFF;
/// A write moved nothing (Wine's STATUS_DISK_FULL).
pub const SHORT_WRITE: u32 = 0xFFFF_FFFE;
/// Most segments per system call (Wine's loop's `iov[64]` from the lane's first version; well
/// under IOV_MAX 1024).
pub const MAX_IOV: usize = 64;

/// file.c's `virtual_locked_preadv` wrapper: bytes read, or `-errno`.
pub type PreadvFn =
    unsafe extern "C" fn(fd: i32, iov: *const libc::iovec, count: i32, off: i64) -> isize;

/// The iovecs for the next call: from byte `done` of a `len`-byte transfer over `page`-sized
/// segments `segs` (the last one may be partial). Returns the count filled.
pub fn fill_iov(
    segs: &[u64],
    page: usize,
    len: usize,
    done: usize,
    iov: &mut [libc::iovec],
) -> usize {
    let mut n = 0;
    let mut at = done;
    while n < iov.len() && at < len {
        let seg = at / page;
        let pos = at % page;
        let take = (page - pos).min(len - at);
        iov[n] = libc::iovec {
            iov_base: (segs[seg] as usize + pos) as *mut libc::c_void,
            iov_len: take,
        };
        at += take;
        n += 1;
    }
    n
}

/// The transfer loop: `call` moves bytes for some iovecs at a file offset and returns the count
/// or `-errno`. Returns 0 (done or end of file), an errno, or [`SHORT_WRITE`] when `write` and a
/// call moved nothing; `*total` = bytes moved.
pub fn transfer(
    segs: &[u64],
    page: usize,
    len: usize,
    off: i64,
    write: bool,
    total: &mut usize,
    mut call: impl FnMut(&[libc::iovec], i64) -> isize,
) -> u32 {
    let mut iov = [libc::iovec {
        iov_base: core::ptr::null_mut(),
        iov_len: 0,
    }; MAX_IOV];
    *total = 0;
    while *total < len {
        let n = fill_iov(segs, page, len, *total, &mut iov);
        let r = call(&iov[..n], off + *total as i64);
        if r < 0 {
            if -r == libc::EINTR as isize {
                continue;
            }
            return (-r) as u32;
        }
        if r == 0 {
            return if write { SHORT_WRITE } else { 0 };
        }
        *total += r as usize;
    }
    0
}

/// NtReadFileScatter with an explicit offset: `len` bytes at `off` into the `page`-sized segments
/// `segs` (FILE_SEGMENT_ELEMENT, one 64-bit pointer each). Returns [`NOT_TAKEN`], 0 or an errno;
/// `*got` = bytes read (0 means end of file).
///
/// # Safety
/// `segs` holds `ceil(len / page)` pointers to writable pages; `got` is valid for one write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_io_scatter(
    fd: i32,
    segs: *const u64,
    len: u32,
    off: i64,
    page: u32,
    preadv: Option<PreadvFn>,
    got: *mut u32,
) -> u32 {
    let Some(preadv) = preadv else {
        return NOT_TAKEN;
    };
    if vmm_nt_file_features() & FILE_IO_VEC == 0 || page == 0 {
        return NOT_TAKEN;
    }
    let (page, len) = (page as usize, len as usize);
    // SAFETY: the caller's contract.
    let segs = unsafe { core::slice::from_raw_parts(segs, len.div_ceil(page)) };
    let mut total = 0;
    let r = transfer(segs, page, len, off, false, &mut total, |iov, at| {
        // SAFETY: the iovecs point into the caller's segments; file.c's wrapper.
        unsafe { preadv(fd, iov.as_ptr(), iov.len() as i32, at) }
    });
    // SAFETY: the caller's contract.
    unsafe { *got = total as u32 };
    r
}

/// NtWriteFileGather with an explicit offset (`len` a multiple of `page`). Returns [`NOT_TAKEN`], 0,
/// [`SHORT_WRITE`] or an errno (EFAULT: STATUS_INVALID_USER_BUFFER); `*put` = bytes written.
///
/// # Safety
/// `segs` holds `len / page` pointers to readable pages; `put` is valid for one write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_io_gather(
    fd: i32,
    segs: *const u64,
    len: u32,
    off: i64,
    page: u32,
    put: *mut u32,
) -> u32 {
    if vmm_nt_file_features() & FILE_IO_VEC == 0 || page == 0 {
        return NOT_TAKEN;
    }
    let (page, len) = (page as usize, len as usize);
    // SAFETY: the caller's contract.
    let segs = unsafe { core::slice::from_raw_parts(segs, len.div_ceil(page)) };
    let mut total = 0;
    let r = transfer(segs, page, len, off, true, &mut total, |iov, at| {
        // SAFETY: the iovecs point into the caller's segments.
        let r = unsafe { libc::pwritev(fd, iov.as_ptr(), iov.len() as i32, at as libc::off_t) };
        if r < 0 {
            -(crate::host::errno() as isize)
        } else {
            r
        }
    });
    // SAFETY: the caller's contract.
    unsafe { *put = total as u32 };
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 4096;

    fn pages(n: usize) -> (Vec<Vec<u8>>, Vec<u64>) {
        let mut bufs: Vec<Vec<u8>> = (0..n).map(|_| vec![0u8; PAGE]).collect();
        let ptrs = bufs.iter_mut().map(|b| b.as_mut_ptr() as u64).collect();
        (bufs, ptrs)
    }

    /// A fake file: `data`, returning at most `cap` bytes per call, an EINTR first if `eintr`.
    fn fake_read<'a>(
        data: &'a [u8],
        cap: usize,
        eintr: &'a mut bool,
    ) -> impl FnMut(&[libc::iovec], i64) -> isize + 'a {
        move |iov, off| {
            if *eintr {
                *eintr = false;
                return -(libc::EINTR as isize);
            }
            let mut at = off as usize;
            let mut moved = 0;
            for v in iov {
                let take = v
                    .iov_len
                    .min(cap - moved)
                    .min(data.len().saturating_sub(at));
                // SAFETY: the test's own pages.
                unsafe {
                    core::ptr::copy_nonoverlapping(data[at..].as_ptr(), v.iov_base.cast(), take)
                };
                moved += take;
                at += take;
                if take < v.iov_len {
                    break;
                }
            }
            moved as isize
        }
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn whole_read_in_one_call_per_64_pages() {
        let (bufs, ptrs) = pages(100);
        let data = pattern(100 * PAGE);
        let mut calls = 0;
        let mut no = false;
        let mut f = fake_read(&data, usize::MAX, &mut no);
        let mut total = 0;
        let r = transfer(&ptrs, PAGE, 100 * PAGE, 0, false, &mut total, |iov, off| {
            calls += 1;
            f(iov, off)
        });
        assert_eq!((r, total, calls), (0, 100 * PAGE, 2));
        assert_eq!(bufs.concat(), data);
    }

    #[test]
    fn short_reads_continue_inside_a_page() {
        let (bufs, ptrs) = pages(5);
        let data = pattern(5 * PAGE);
        let mut eintr = true;
        let mut total = 0;
        let r = transfer(
            &ptrs,
            PAGE,
            5 * PAGE,
            0,
            false,
            &mut total,
            fake_read(&data, 1000, &mut eintr),
        );
        assert_eq!((r, total), (0, 5 * PAGE));
        assert_eq!(bufs.concat(), data);
    }

    #[test]
    fn read_stops_at_end_of_file() {
        let (bufs, ptrs) = pages(4);
        let data = pattern(PAGE + 100);
        let mut no = false;
        let mut total = 0;
        let r = transfer(
            &ptrs,
            PAGE,
            4 * PAGE,
            0,
            false,
            &mut total,
            fake_read(&data, usize::MAX, &mut no),
        );
        assert_eq!((r, total), (0, PAGE + 100));
        assert_eq!(&bufs[0][..], &data[..PAGE]);
        assert_eq!(&bufs[1][..100], &data[PAGE..]);
    }

    #[test]
    fn partial_last_segment_and_offset() {
        let mut iov = [libc::iovec {
            iov_base: core::ptr::null_mut(),
            iov_len: 0,
        }; MAX_IOV];
        let segs = [0x10000u64, 0x20000, 0x30000];
        assert_eq!(fill_iov(&segs, PAGE, 2 * PAGE + 10, 0, &mut iov), 3);
        assert_eq!(iov[2].iov_len, 10);
        assert_eq!(fill_iov(&segs, PAGE, 2 * PAGE + 10, PAGE + 5, &mut iov), 2);
        assert_eq!(
            (iov[0].iov_base as usize, iov[0].iov_len),
            (0x20005, PAGE - 5)
        );
        assert_eq!(iov[1].iov_base as usize, 0x30000);
    }

    #[test]
    fn errors_and_zero_writes() {
        let (_b, ptrs) = pages(2);
        let mut total = 0;
        assert_eq!(
            transfer(
                &ptrs,
                PAGE,
                2 * PAGE,
                0,
                false,
                &mut total,
                |_, _| -(libc::EIO as isize)
            ),
            libc::EIO as u32
        );
        assert_eq!(
            transfer(&ptrs, PAGE, 2 * PAGE, 0, true, &mut total, |_, _| 0),
            SHORT_WRITE
        );
        let mut first = true;
        let r = transfer(&ptrs, PAGE, 2 * PAGE, 0, true, &mut total, |_, _| {
            if std::mem::take(&mut first) {
                PAGE as isize + 1
            } else {
                -(libc::EFAULT as isize)
            }
        });
        assert_eq!((r, total), (libc::EFAULT as u32, PAGE + 1));
    }

    #[test]
    fn real_file_round_trip() {
        let path = std::env::temp_dir().join(format!("vmm-iovec-{}", std::process::id()));
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
        let (mut src, sptrs) = pages(70);
        let data = pattern(70 * PAGE);
        for (i, b) in src.iter_mut().enumerate() {
            b.copy_from_slice(&data[i * PAGE..(i + 1) * PAGE]);
        }
        let mut total = 0;
        let r = transfer(
            &sptrs,
            PAGE,
            70 * PAGE,
            PAGE as i64,
            true,
            &mut total,
            |iov, at| {
                // SAFETY: the test's own pages and file.
                let r = unsafe { libc::pwritev(fd, iov.as_ptr(), iov.len() as i32, at) };
                if r < 0 {
                    -(crate::host::errno() as isize)
                } else {
                    r
                }
            },
        );
        assert_eq!((r, total), (0, 70 * PAGE));
        let (dst, dptrs) = pages(70);
        let r = transfer(
            &dptrs,
            PAGE,
            70 * PAGE,
            PAGE as i64,
            false,
            &mut total,
            |iov, at| {
                // SAFETY: as above.
                let r = unsafe { libc::preadv(fd, iov.as_ptr(), iov.len() as i32, at) };
                if r < 0 {
                    -(crate::host::errno() as isize)
                } else {
                    r
                }
            },
        );
        assert_eq!((r, total), (0, 70 * PAGE));
        assert_eq!(dst.concat(), data);
        drop(f);
        let _ = std::fs::remove_file(path);
    }
}
