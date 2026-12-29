// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! The Linux host (a test host only, see the parent module): glibc and Linux system calls with the
//! Darwin calls' meaning.

use core::ffi::c_char;

/// Linux has no close-every-descriptor spawn flag: children inherit what is not close-on-exec.
pub const SPAWN_CLOEXEC_DEFAULT: i32 = 0;

/// The child keeps `fd`: a dup2 onto itself, which clears its close-on-exec flag in the child
/// (glibc 2.29+); Linux has no close-everything flag to override.
///
/// # Safety
/// `actions` is an initialised file action list.
pub unsafe fn posix_spawn_file_actions_addinherit_np(
    actions: *mut libc::posix_spawn_file_actions_t,
    fd: libc::c_int,
) -> libc::c_int {
    // SAFETY: the caller's contract.
    unsafe { libc::posix_spawn_file_actions_adddup2(actions, fd, fd) }
}

/// The Darwin host's `move_pages` on Linux: `mremap` to the fixed address.
///
/// # Safety
/// Both ranges are page-aligned mappings of this process; `dst`'s old contents are discarded.
pub unsafe fn move_pages(src: *mut u8, dst: *mut u8, len: usize) -> bool {
    // SAFETY: the caller's contract on the ranges.
    let p = unsafe {
        libc::mremap(
            src.cast(),
            len,
            len,
            libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
            dst.cast::<libc::c_void>(),
        )
    };
    p == dst.cast()
}

/// Linux has no per-process page size: ENOTSUP (the child keeps the host's pages).
///
/// # Safety
/// None.
pub unsafe fn posix_spawnattr_set_4k_page_size_np(
    _attr: *mut libc::posix_spawnattr_t,
) -> libc::c_int {
    libc::ENOTSUP
}

/// `posix_spawnattr_setflags`: the child starts a new session (glibc's value).
pub const POSIX_SPAWN_SETSID: libc::c_short = libc::POSIX_SPAWN_SETSID as libc::c_short;
/// Linux's spawn has no address space randomisation flag: none.
pub const POSIX_SPAWN_DISABLE_ASLR: libc::c_short = 0;

/// Whether a socket address (its bytes, at least 2) is a Unix one: Linux's family is 2 bytes.
#[inline]
pub fn sun_is_unix(sun: &[u8]) -> bool {
    u16::from_ne_bytes([sun[0], sun[1]]) == libc::AF_UNIX as u16
}

/// Linux socket addresses carry no length byte: nothing.
#[inline]
pub fn set_sun_len(_sun: &mut libc::sockaddr_un, _len: u8) {}

/// A socket address's length: the family's 2 bytes and the path up to its NUL, as Darwin's
/// length byte holds it.
#[inline]
pub fn sun_len(sun: &libc::sockaddr_un) -> u8 {
    let n = sun
        .sun_path
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(sun.sun_path.len());
    (2 + n) as u8
}

/// Linux files have no BSD flags.
#[inline]
pub fn st_flags(_sb: &libc::stat) -> u32 {
    0
}

/// The length of a directory entry's name (Linux has no `d_namlen`).
///
/// # Safety
/// `e` is a valid entry from `readdir`.
#[inline]
pub unsafe fn d_namlen(e: *const libc::dirent) -> usize {
    // SAFETY: the caller's contract: d_name is NUL-terminated.
    unsafe { libc::strlen((*e).d_name.as_ptr()) }
}

/// Linux has no SO_NOSIGPIPE; on the test host SIGPIPE is ignored (the Rust runtime does that).
///
/// # Safety
/// None.
#[inline]
pub unsafe fn no_sigpipe(_fd: i32) {}

unsafe extern "C" {
    #[link_name = "environ"]
    static ENVIRON: *const *const c_char;
}

/// The process's environment block.
///
/// # Safety
/// None beyond libc's: the environment is not being changed concurrently.
#[inline]
pub unsafe fn environ() -> *const *const c_char {
    // SAFETY: glibc's environ is always defined.
    unsafe { ENVIRON }
}

/// The path of the file open as `fd` (its `/proc/self/fd` link), NUL-terminated in `buf`;
/// its length.
pub fn fd_path(fd: i32, buf: &mut [u8; 1024]) -> Option<usize> {
    let mut link = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0";
    let (mut digits, mut v, mut n) = ([0u8; 10], fd as u32, 0);
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for i in 0..n {
        link[14 + i] = digits[n - 1 - i];
    }
    // SAFETY: link is NUL-terminated; readlink writes at most buf.len() - 1 bytes into buf.
    let len =
        unsafe { libc::readlink(link.as_ptr().cast(), buf.as_mut_ptr().cast(), buf.len() - 1) };
    if len <= 0 {
        return None;
    }
    buf[len as usize] = 0;
    Some(len as usize)
}

/// Linux has no code signatures to register: None (no carrier is ever mapped there).
pub fn add_file_sigs(_fd: i32, _off: u32, _size: u32) -> Option<u64> {
    None
}

/// Linux has no reusable pages: MEM_RESET is `MADV_DONTNEED`, MEM_RESET_UNDO reports data lost.
pub const REUSABLE: bool = false;

/// No `MADV_FREE_REUSABLE` on Linux.
///
/// # Safety
/// None.
pub unsafe fn madvise_reusable(_addr: usize, _len: usize) -> bool {
    false
}

/// No `MADV_FREE_REUSE` on Linux.
///
/// # Safety
/// None.
pub unsafe fn madvise_reuse(_addr: usize, _len: usize) {}

/// `madvise(MADV_DONTNEED)` (Linux: private pages read back as zero).
///
/// # Safety
/// The range's contents may be discarded.
pub unsafe fn madvise_dontneed(addr: usize, len: usize) {
    // SAFETY: the caller's contract.
    unsafe { libc::madvise(addr as *mut _, len, libc::MADV_DONTNEED) };
}

/// No page dispositions on Linux.
pub fn page_range_query(_addr: usize, _len: usize, _out: &mut [i32]) -> bool {
    false
}
