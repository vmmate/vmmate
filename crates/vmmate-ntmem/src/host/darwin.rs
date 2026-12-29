// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! The Darwin host (the product): libSystem calls and BSD structure fields, as the modules used
//! them before the split.

use core::ffi::c_char;

unsafe extern "C" {
    /// The child keeps `fd` although the spawn closes every descriptor not named.
    pub fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
    /// The child runs with 4 KiB pages.
    pub fn posix_spawnattr_set_4k_page_size_np(attr: *mut libc::posix_spawnattr_t) -> libc::c_int;
}

/// Move the pages of `[src, src+len)` (anonymous, page-aligned) to `dst`, replacing whatever was
/// mapped there, without copying them (`mach_vm_remap` of the same task, VM_FLAGS_OVERWRITE); the
/// protection is `src`'s and the inheritance copy, as a MAP_PRIVATE mapping. On success `src` is
/// unmapped; false, with `dst` unchanged and `src` still the caller's, when the kernel refuses.
///
/// # Safety
/// Both ranges are page-aligned mappings of this process; `dst`'s old contents are discarded.
pub unsafe fn move_pages(src: *mut u8, dst: *mut u8, len: usize) -> bool {
    unsafe extern "C" {
        fn mach_vm_remap(
            target: libc::mach_port_t,
            address: *mut u64,
            size: u64,
            mask: u64,
            flags: libc::c_int,
            src_task: libc::mach_port_t,
            src_address: u64,
            copy: libc::boolean_t,
            cur: *mut libc::vm_prot_t,
            max: *mut libc::vm_prot_t,
            inheritance: libc::vm_inherit_t,
        ) -> libc::kern_return_t;
    }
    const VM_FLAGS_FIXED: libc::c_int = 0;
    const VM_FLAGS_OVERWRITE: libc::c_int = 0x4000;
    const VM_INHERIT_COPY: libc::vm_inherit_t = 1;
    let (mut at, mut cur, mut max) = (dst as u64, 0, 0);
    // SAFETY: a remap within this task; the caller's contract on the ranges.
    let kr = unsafe {
        #[allow(
            deprecated,
            reason = "libc marks mach_task_self deprecated in favour of the mach2 crate"
        )]
        let task = libc::mach_task_self();
        mach_vm_remap(
            task,
            &mut at,
            len as u64,
            0,
            VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE,
            task,
            src as u64,
            0,
            &mut cur,
            &mut max,
            VM_INHERIT_COPY,
        )
    };
    if kr != 0 {
        return false;
    }
    if at != dst as u64 {
        // (never with VM_FLAGS_FIXED) a mapping somewhere else: undo it, dst is unchanged
        // SAFETY: the region the kernel just made for us.
        unsafe { libc::munmap(at as *mut libc::c_void, len) };
        return false;
    }
    // SAFETY: src is the caller's mapping, now moved.
    unsafe { libc::munmap(src.cast(), len) };
    true
}

/// `posix_spawnattr_setflags`' close-every-descriptor-not-named flag.
pub const SPAWN_CLOEXEC_DEFAULT: i32 = libc::POSIX_SPAWN_CLOEXEC_DEFAULT;

/// `posix_spawnattr_setflags`: the child starts a new session (Darwin's value).
pub const POSIX_SPAWN_SETSID: libc::c_short = 0x0400;
/// `posix_spawnattr_setflags`: the child runs without address space randomisation.
pub const POSIX_SPAWN_DISABLE_ASLR: libc::c_short = 0x0100;

/// Whether a socket address (its bytes) is a Unix one: BSD's family byte follows the length byte.
#[inline]
pub fn sun_is_unix(sun: &[u8]) -> bool {
    sun[1] == libc::AF_UNIX as u8
}

/// Sets a socket address's BSD length byte.
#[inline]
pub fn set_sun_len(sun: &mut libc::sockaddr_un, len: u8) {
    sun.sun_len = len;
}

/// A socket address's length (its BSD length byte).
#[inline]
pub fn sun_len(sun: &libc::sockaddr_un) -> u8 {
    sun.sun_len
}

/// A file's BSD flags (`chflags`).
#[inline]
pub fn st_flags(sb: &libc::stat) -> u32 {
    sb.st_flags
}

/// The length of a directory entry's name.
///
/// # Safety
/// `e` is a valid entry from `readdir`.
#[inline]
pub unsafe fn d_namlen(e: *const libc::dirent) -> usize {
    // SAFETY: the caller's contract.
    unsafe { (*e).d_namlen as usize }
}

/// Writing to a socket whose peer is gone fails with EPIPE instead of raising SIGPIPE.
///
/// # Safety
/// `fd` is a socket.
#[inline]
pub unsafe fn no_sigpipe(fd: i32) {
    let one: libc::c_int = 1;
    // SAFETY: the caller's contract; `one` is a live local.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const one).cast(),
            4,
        )
    };
}

/// The process's environment block.
///
/// # Safety
/// None beyond libc's: the environment is not being changed concurrently.
#[inline]
pub unsafe fn environ() -> *const *const c_char {
    // SAFETY: _NSGetEnviron returns a valid pointer to the environment pointer.
    unsafe { *libc::_NSGetEnviron() as *const *const c_char }
}

/// The path of the file open as `fd` (`F_GETPATH`), NUL-terminated in `buf`; its length.
pub fn fd_path(fd: i32, buf: &mut [u8; 1024]) -> Option<usize> {
    // SAFETY: F_GETPATH writes at most MAXPATHLEN (1024) bytes, the NUL included, into buf.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } != 0 {
        return None;
    }
    buf.iter().position(|&b| b == 0)
}

/// Register the code signature of the file open as `fd`, `size` bytes at offset `off`
/// (`fcntl(F_ADDFILESIGS_RETURN)`, as dyld does before it maps a segment): the end of the file range
/// the signature covers, or None when the kernel refuses it.
pub fn add_file_sigs(fd: i32, off: u32, size: u32) -> Option<u64> {
    const F_ADDFILESIGS_RETURN: libc::c_int = 97;
    #[repr(C)]
    struct FSignatures {
        fs_file_start: libc::off_t,
        fs_blob_start: *mut libc::c_void,
        fs_blob_size: libc::size_t,
        fs_fsignatures_size: libc::size_t,
        fs_cdhash: [u8; 20],
        fs_hash_type: libc::c_int,
    }
    let mut fs = FSignatures {
        fs_file_start: 0,
        fs_blob_start: off as usize as *mut libc::c_void,
        fs_blob_size: size as usize,
        fs_fsignatures_size: 0,
        fs_cdhash: [0; 20],
        fs_hash_type: 0,
    };
    // SAFETY: an fsignatures_t the kernel reads and updates (fs_file_start); fs_blob_start is a
    // file offset, not a pointer, for a signature inside the file.
    let rc = unsafe { libc::fcntl(fd, F_ADDFILESIGS_RETURN, &mut fs as *mut FSignatures) };
    (rc == 0 && fs.fs_file_start >= 0).then_some(fs.fs_file_start as u64)
}

/// MEM_RESET's reusable pages exist (`MADV_FREE_REUSABLE` / `MADV_FREE_REUSE`, vmreset.rs).
pub const REUSABLE: bool = true;

/// `madvise(MADV_FREE_REUSABLE)`: true on success.
///
/// # Safety
/// The range's contents may be discarded.
pub unsafe fn madvise_reusable(addr: usize, len: usize) -> bool {
    // SAFETY: the caller's contract.
    unsafe { libc::madvise(addr as *mut _, len, libc::MADV_FREE_REUSABLE) == 0 }
}

/// `madvise(MADV_FREE_REUSE)`.
///
/// # Safety
/// The range is mapped memory the caller owns.
pub unsafe fn madvise_reuse(addr: usize, len: usize) {
    // SAFETY: the caller's contract.
    unsafe { libc::madvise(addr as *mut _, len, libc::MADV_FREE_REUSE) };
}

/// `madvise(MADV_DONTNEED)` (Darwin: deactivate only).
///
/// # Safety
/// The range's contents may be discarded.
pub unsafe fn madvise_dontneed(addr: usize, len: usize) {
    // SAFETY: the caller's contract.
    unsafe { libc::madvise(addr as *mut _, len, libc::MADV_DONTNEED) };
}

unsafe extern "C" {
    fn mach_vm_page_range_query(
        task: libc::mach_port_t,
        addr: u64,
        size: u64,
        dispositions: u64,
        count: *mut u64,
    ) -> i32;
    static mach_task_self_: libc::mach_port_t;
}

/// `mach_vm_page_range_query` of `[addr, addr+len)` into one disposition per host page of
/// `out`: true when the kernel answered for every page.
pub fn page_range_query(addr: usize, len: usize, out: &mut [i32]) -> bool {
    let mut n = out.len() as u64;
    // SAFETY: `out` holds `n` dispositions; the query only reads the task's map.
    let kr = unsafe {
        mach_vm_page_range_query(
            mach_task_self_,
            addr as u64,
            len as u64,
            out.as_mut_ptr() as u64,
            &mut n,
        )
    };
    kr == 0 && n == out.len() as u64
}
