//! The streamed copy behind a copy-on-write clone.
//!
//! The controller clones what it installs from the descriptor it opened and checked
//! (`fclonefileat`). A clone cannot leave its volume: since the download and unpack caches moved
//! to an external disk (storage move, 2026-11-07) every clone of a folder from there failed with
//! EXDEV. [`clone_or_copy`] runs the clone and, when it fails with EXDEV or ENOTSUP, copies the
//! bytes instead, with the clone's guarantees:
//!
//! - the copy is read from the descriptor that was checked (a file with `pread`, its offset left
//!   alone; a folder's entries each opened relative to their folder's descriptor with
//!   `O_NOFOLLOW`), whatever happens to the source's path meanwhile;
//! - a link inside a folder is copied as a link (as `clonefile` with `CLONE_NOFOLLOW`), never
//!   followed; anything that is not a file, a folder or a link is refused;
//! - it is built under a temporary name beside `dst`, every write relative to a descriptor of the
//!   tree being built, and renamed into place without replacing anything: `dst` either appears
//!   whole or not at all, and a failure leaves nothing behind;
//! - permission bits (setuid, setgid and sticky dropped) and modification times are kept;
//! - at most `cap` bytes are copied, counted as they are read (a source still growing stops), and
//!   a file is only started while its size still leaves `reserve` bytes free on the destination
//!   (a clone costs no space, a copy does).

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub mod folder;

/// Deepest folder nesting copied (each level holds two descriptors).
pub const MAX_DEPTH: usize = 64;

/// Whether a clone that failed with `e` is done by a streamed copy instead: another volume
/// (EXDEV) or a volume that cannot clone (ENOTSUP / EOPNOTSUPP, e.g. exFAT or HFS+).
pub fn needs_copy(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(c) if c == libc::EXDEV || c == libc::ENOTSUP || c == libc::EOPNOTSUPP)
}

/// Clone the file or folder open as `src` to `dst` (which must not exist) with `clone`, or copy
/// it ([`copy`]) when the clone fails for a reason [`needs_copy`] accepts. Any other clone error
/// is returned as it is. Returns whether the bytes were copied.
pub fn clone_or_copy(
    src: BorrowedFd<'_>,
    dst: &Path,
    is_dir: bool,
    cap: u64,
    reserve: u64,
    clone: impl FnOnce(BorrowedFd<'_>, &Path) -> io::Result<()>,
) -> io::Result<bool> {
    match clone(src, dst) {
        Ok(()) => Ok(false),
        Err(e) if needs_copy(&e) => copy(src, dst, is_dir, cap, reserve).map(|_| true),
        Err(e) => Err(e),
    }
}

/// Copy the file or folder open as `src` into a new `dst` (see the module notes). Returns the
/// bytes copied. A cap exceeded is `ErrorKind::FileTooLarge`, the reserve reached
/// `ErrorKind::StorageFull`.
pub fn copy(
    src: BorrowedFd<'_>,
    dst: &Path,
    is_dir: bool,
    cap: u64,
    reserve: u64,
) -> io::Result<u64> {
    let name = dst
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "destination has no name"))?;
    let parent = match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", dst.display()),
        ));
    }
    let pfd = open_at(
        libc::AT_FDCWD,
        cpath(parent.as_os_str())?.as_c_str(),
        libc::O_RDONLY | libc::O_DIRECTORY,
    )?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(format!(".xdev-{}-{}", std::process::id(), nanos()));
    let tmp = cpath(&tmp_name)?;
    let final_name = cpath(name)?;
    let mut b = Budget {
        cap,
        reserve,
        copied: 0,
    };
    let r = (|| {
        let st = fstat(src)?;
        let fmt = st.st_mode & libc::S_IFMT;
        if is_dir != (fmt == libc::S_IFDIR) || (!is_dir && fmt != libc::S_IFREG) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the source is not what was checked",
            ));
        }
        if is_dir {
            copy_dir(src, &pfd, &tmp, &st, &mut b, 0)?;
        } else {
            copy_file(src, &pfd, &tmp, &st, &mut b)?;
        }
        rename_excl(&pfd, &tmp, &final_name)
    })();
    if let Err(e) = r {
        let _ = remove_tree(&parent.join(&tmp_name));
        return Err(e);
    }
    Ok(b.copied)
}

/// What a copy may still take: `cap` bytes in all, never below `reserve` bytes free.
struct Budget {
    cap: u64,
    reserve: u64,
    copied: u64,
}

fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

fn cpath(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in a path"))
}

fn cvt(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `openat` relative to the folder descriptor `dir` (or AT_FDCWD), never following a final link.
fn open_at(dir: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    loop {
        // SAFETY: name is NUL-terminated; dir is an open descriptor or AT_FDCWD.
        let fd = unsafe {
            libc::openat(
                dir,
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            // SAFETY: a fresh descriptor this call owns.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    // SAFETY: a zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd open, st a valid out pointer.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
    Ok(st)
}

/// Permission bits kept on the copy: setuid, setgid and sticky never are.
fn perm(st: &libc::stat) -> libc::mode_t {
    st.st_mode & 0o777
}

/// The source's access and modification times onto `fd`.
fn set_times(fd: &OwnedFd, st: &libc::stat) -> io::Result<()> {
    let ts = [
        libc::timespec {
            tv_sec: st.st_atime,
            tv_nsec: st.st_atime_nsec as _,
        },
        libc::timespec {
            tv_sec: st.st_mtime,
            tv_nsec: st.st_mtime_nsec as _,
        },
    ];
    // SAFETY: fd open, ts two valid timespecs.
    cvt(unsafe { libc::futimens(fd.as_raw_fd(), ts.as_ptr()) })
}

fn too_large(cap: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        format!("the source is over {cap} bytes"),
    )
}

/// A new file `name` in `dir` with the bytes of `src` (read from offset 0 with pread).
fn copy_file(
    src: BorrowedFd<'_>,
    dir: &OwnedFd,
    name: &CStr,
    st: &libc::stat,
    b: &mut Budget,
) -> io::Result<()> {
    if (st.st_size as u64).saturating_add(b.copied) > b.cap {
        return Err(too_large(b.cap));
    }
    // SAFETY: a zeroed statvfs is a valid out buffer.
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: dir open, vfs a valid out pointer.
    cvt(unsafe { libc::fstatvfs(dir.as_raw_fd(), &mut vfs) })?;
    let free = (vfs.f_bavail as u64).saturating_mul(vfs.f_frsize as u64);
    if free < (st.st_size as u64).saturating_add(b.reserve) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "{free} bytes free: copying {} bytes would pass the {} byte reserve",
                st.st_size, b.reserve
            ),
        ));
    }
    let out = open_at(
        dir.as_raw_fd(),
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )?;
    let mut buf = vec![0u8; 1 << 20];
    let mut off: u64 = 0;
    loop {
        // SAFETY: buf is valid for buf.len() bytes; src is open.
        let n = unsafe {
            libc::pread(
                src.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                off as libc::off_t,
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        off += n as u64;
        b.copied += n as u64;
        if b.copied > b.cap {
            return Err(too_large(b.cap));
        }
        let mut w = &buf[..n];
        while !w.is_empty() {
            // SAFETY: w is valid for w.len() bytes; out is open.
            let k = unsafe { libc::write(out.as_raw_fd(), w.as_ptr().cast(), w.len()) };
            if k < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            w = &w[k as usize..];
        }
    }
    copy_quarantine(src, &out)?;
    // SAFETY: out open.
    cvt(unsafe { libc::fchmod(out.as_raw_fd(), perm(st)) })?;
    set_times(&out, st)?;
    // SAFETY: out open.
    cvt(unsafe { libc::fsync(out.as_raw_fd()) })
}

/// Copy `com.apple.quarantine` from `src` to `dst` when the source has it.
/// Missing xattr support on the destination fails only when the source carried the mark.
#[cfg(target_vendor = "apple")]
fn copy_quarantine(src: BorrowedFd<'_>, dst: &OwnedFd) -> io::Result<()> {
    let attr = c"com.apple.quarantine";
    for _ in 0..4 {
        // SAFETY: src is open, attr is NUL-terminated.
        let len = unsafe {
            libc::fgetxattr(
                src.as_raw_fd(),
                attr.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                0,
            )
        };
        if len < 0 {
            let e = io::Error::last_os_error();
            if matches!(
                e.raw_os_error(),
                Some(c) if c == libc::ENOATTR || c == libc::ENOTSUP || c == libc::EOPNOTSUPP
            ) {
                return Ok(());
            }
            return Err(e);
        }
        let len = len as usize;
        let mut buf = vec![0u8; len];
        let ptr = if len == 0 {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast()
        };
        // SAFETY: src is open, attr is NUL-terminated, ptr is valid for len bytes.
        let got = unsafe { libc::fgetxattr(src.as_raw_fd(), attr.as_ptr(), ptr, len, 0, 0) };
        if got < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ERANGE) {
                continue;
            }
            if e.raw_os_error() == Some(libc::ENOATTR) {
                return Ok(());
            }
            return Err(e);
        }
        let got = got as usize;
        let wptr = if got == 0 {
            std::ptr::null()
        } else {
            buf.as_ptr().cast()
        };
        // SAFETY: dst is open, attr is NUL-terminated, wptr is valid for got bytes.
        let rc = unsafe { libc::fsetxattr(dst.as_raw_fd(), attr.as_ptr(), wptr, got, 0, 0) };
        return cvt(rc);
    }
    Err(io::Error::from_raw_os_error(libc::ERANGE))
}

#[cfg(not(target_vendor = "apple"))]
fn copy_quarantine(_src: BorrowedFd<'_>, _dst: &OwnedFd) -> io::Result<()> {
    Ok(())
}

/// A new folder `name` in `dir` with the entries of the folder open as `src`.
fn copy_dir(
    src: BorrowedFd<'_>,
    dir: &OwnedFd,
    name: &CStr,
    st: &libc::stat,
    b: &mut Budget,
    depth: usize,
) -> io::Result<()> {
    if depth >= MAX_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "folders nested too deep",
        ));
    }
    // SAFETY: dir open, name NUL-terminated.
    cvt(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) })?;
    let out = open_at(dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY)?;
    // the entries from a descriptor of our own: readdir moves its offset
    let list = open_at(src.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
    for entry in read_dir(list)? {
        // SAFETY: a zeroed stat is a valid out buffer.
        let mut est: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: src open, entry NUL-terminated, est a valid out pointer; a link is not followed.
        cvt(unsafe {
            libc::fstatat(
                src.as_raw_fd(),
                entry.as_ptr(),
                &mut est,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        match est.st_mode & libc::S_IFMT {
            libc::S_IFLNK => {
                let target = read_link_at(src, &entry)?;
                // SAFETY: both strings NUL-terminated, out open.
                cvt(unsafe { libc::symlinkat(target.as_ptr(), out.as_raw_fd(), entry.as_ptr()) })?;
            }
            libc::S_IFREG => {
                let f = open_child(src, &entry, libc::O_RDONLY | libc::O_NONBLOCK, &est)?;
                copy_file(f_borrow(&f), &out, &entry, &est, b)?;
            }
            libc::S_IFDIR => {
                let d = open_child(src, &entry, libc::O_RDONLY | libc::O_DIRECTORY, &est)?;
                copy_dir(f_borrow(&d), &out, &entry, &est, b, depth + 1)?;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} is not a file, a folder or a link",
                        String::from_utf8_lossy(entry.to_bytes())
                    ),
                ));
            }
        }
    }
    // SAFETY: out open.
    cvt(unsafe { libc::fchmod(out.as_raw_fd(), perm(st)) })?;
    set_times(&out, st)
}

fn f_borrow(fd: &OwnedFd) -> BorrowedFd<'_> {
    use std::os::fd::AsFd;
    fd.as_fd()
}

/// Entry `name` of the folder `dir`, opened without following a link, and checked to be the
/// object `fstatat` saw (a swap between the two fails).
fn open_child(
    dir: BorrowedFd<'_>,
    name: &CStr,
    flags: libc::c_int,
    seen: &libc::stat,
) -> io::Result<OwnedFd> {
    let fd = open_at(dir.as_raw_fd(), name, flags)?;
    let st = fstat(f_borrow(&fd))?;
    if st.st_dev != seen.st_dev
        || st.st_ino != seen.st_ino
        || st.st_mode & libc::S_IFMT != seen.st_mode & libc::S_IFMT
    {
        return Err(io::Error::other(format!(
            "{} changed while it was copied",
            String::from_utf8_lossy(name.to_bytes())
        )));
    }
    Ok(fd)
}

fn read_link_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<CString> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
    // SAFETY: dir open, name NUL-terminated, buf valid for buf.len() bytes.
    let n = unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let n = n as usize;
    if n >= buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "link target too long",
        ));
    }
    buf.truncate(n);
    CString::new(buf).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "NUL in a link"))
}

/// The names in the folder open as `fd` (consumed), without "." and "..".
fn read_dir(fd: OwnedFd) -> io::Result<Vec<CString>> {
    use std::os::fd::IntoRawFd;
    let raw = fd.into_raw_fd();
    // SAFETY: raw is an open folder descriptor; fdopendir takes it over (closedir closes it).
    let d = unsafe { libc::fdopendir(raw) };
    if d.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: fdopendir failed, so raw is still ours.
        unsafe { libc::close(raw) };
        return Err(e);
    }
    let mut names = Vec::new();
    let r = loop {
        // readdir signals an error only through errno
        set_errno0();
        // SAFETY: d is an open DIR.
        let ent = unsafe { libc::readdir(d) };
        if ent.is_null() {
            let e = io::Error::last_os_error();
            break if e.raw_os_error().unwrap_or(0) == 0 {
                Ok(())
            } else {
                Err(e)
            };
        }
        // SAFETY: d_name is NUL-terminated inside the entry readdir returned.
        let n = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        if n.to_bytes() != b"." && n.to_bytes() != b".." {
            names.push(n.to_owned());
        }
    };
    // SAFETY: d open, closed once.
    unsafe { libc::closedir(d) };
    r.map(|()| names)
}

fn set_errno0() {
    // SAFETY: the thread's errno location is always valid.
    unsafe {
        #[cfg(target_vendor = "apple")]
        {
            *libc::__error() = 0;
        }
        #[cfg(target_os = "linux")]
        {
            *libc::__errno_location() = 0;
        }
    }
}

/// Rename `from` to `to` in `dir`, failing (EEXIST) rather than replacing anything there.
fn rename_excl(dir: &OwnedFd, from: &CStr, to: &CStr) -> io::Result<()> {
    let d = dir.as_raw_fd();
    // SAFETY: d open, both names NUL-terminated.
    #[cfg(target_vendor = "apple")]
    let rc = unsafe { libc::renameatx_np(d, from.as_ptr(), d, to.as_ptr(), libc::RENAME_EXCL) };
    // SAFETY: as above.
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::renameat2(d, from.as_ptr(), d, to.as_ptr(), libc::RENAME_NOREPLACE) };
    cvt(rc)
}

/// Remove a temporary tree this module made (`remove_dir_all` never follows a link).
fn remove_tree(p: &PathBuf) -> io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => {
            make_writable(p);
            std::fs::remove_dir_all(p)
        }
        Ok(_) => std::fs::remove_file(p),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Owner write and search on every folder of a partial tree, so a copied read-only folder does
/// not keep its own removal from working.
fn make_writable(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return;
    };
    if !m.is_dir() {
        return;
    }
    let _ = std::fs::set_permissions(
        p,
        std::fs::Permissions::from_mode(m.permissions().mode() | 0o700),
    );
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            make_writable(&e.path());
        }
    }
}

#[cfg(test)]
mod tests;
