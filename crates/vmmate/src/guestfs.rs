//! The controller's file I/O inside directories a guest can write (an environment, its prefix,
//! a run's `guest/` directory).
//!
//! The controller runs outside the sandbox, so a path it follows through a link a guest planted
//! lets the guest choose what the controller writes or reads anywhere the user can (2026-10-19:
//! `system.reg.vmmate-tmp` written with `std::fs::write`, which follows a planted symlink: an
//! arbitrary file write as the user). Here every path is resolved from a trusted root (a
//! directory the controller made and no guest can replace, e.g. the environment directory) one
//! component at a time with `O_NOFOLLOW | O_DIRECTORY`, and the file itself is opened relative
//! to that directory descriptor:
//! - writes go to a temporary name created `O_CREAT | O_EXCL | O_NOFOLLOW`, are fsync'd and
//!   `renameat` into place within the same directory (rename replaces a link, never follows it);
//!   a leftover temporary is removed with `unlinkat` (which removes a link itself) first, and only
//!   when it is a regular file or a link;
//! - reads open the file `O_NOFOLLOW`, check with `fstat` on that descriptor that it is a regular
//!   file, and read at most a cap: no check-then-read gap.

use std::ffi::CString;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use crate::error::{Error, Result};

fn cstr(p: &std::ffi::OsStr) -> Result<CString> {
    CString::new(p.as_bytes()).map_err(|_| Error::InvalidArgument("NUL in path".into()))
}

fn last_err(what: &str, p: &Path) -> Error {
    Error::io_path(what, p, std::io::Error::last_os_error())
}

/// Open `dir` (equal to `root` or below it) as a directory, refusing any link or `..` on the way.
/// `root` is the controller's own directory (an environment): its parent is controller-only and
/// the sandbox denies writes to the directory itself; it is still opened `O_NOFOLLOW` and must be
/// a directory of this user (a link there is refused, never followed).
pub fn open_dir(root: &Path, dir: &Path) -> Result<OwnedFd> {
    let rel = dir.strip_prefix(root).map_err(|_| {
        Error::PolicyViolation(format!("{} is outside {}", dir.display(), root.display()))
    })?;
    let r = cstr(root.as_os_str())?;
    // SAFETY: r is a valid NUL-terminated string.
    let fd = unsafe {
        libc::open(
            r.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
                Error::PolicyViolation(format!("{} is a link or not a directory", root.display()))
            }
            _ => Error::io_path("open", root, e),
        });
    }
    // SAFETY: fd was just opened and is owned here.
    let mut cur = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: zeroed stat is a valid out buffer; cur is open; getuid cannot fail.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `cur` is open; `st` a local out-buffer
    if unsafe { libc::fstat(cur.as_raw_fd(), &mut st) } != 0
        // SAFETY: getuid has no preconditions and cannot fail
        || st.st_uid != unsafe { libc::getuid() }
    {
        return Err(Error::PolicyViolation(format!(
            "{} is not a directory of this user",
            root.display()
        )));
    }
    for c in rel.components() {
        let Component::Normal(name) = c else {
            return Err(Error::PolicyViolation(format!(
                "{} has a `..` or root component",
                dir.display()
            )));
        };
        let n = cstr(name)?;
        // SAFETY: cur is an open directory, n a valid name.
        let fd = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                n.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            // ELOOP / ENOTDIR: a link or a file where a directory should be
            return Err(match e.raw_os_error() {
                Some(libc::ELOOP) | Some(libc::ENOTDIR) => Error::PolicyViolation(format!(
                    "{} passes through a link or a file ({name:?})",
                    dir.display()
                )),
                _ => Error::io_path("open", dir, e),
            });
        }
        // SAFETY: fd was just opened and is owned here.
        cur = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Ok(cur)
}

/// Like [`open_dir`], creating missing directories (mode 0755) on the way; an existing link is
/// still refused.
pub fn create_dir_all(root: &Path, dir: &Path) -> Result<OwnedFd> {
    let rel = dir.strip_prefix(root).map_err(|_| {
        Error::PolicyViolation(format!("{} is outside {}", dir.display(), root.display()))
    })?;
    let mut cur = open_dir(root, root)?;
    let mut path = root.to_path_buf();
    for c in rel.components() {
        let Component::Normal(name) = c else {
            return Err(Error::PolicyViolation(format!(
                "{} has a `..` or root component",
                dir.display()
            )));
        };
        let n = cstr(name)?;
        path.push(name);
        // SAFETY: cur is an open directory, n a valid name.
        let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), n.as_ptr(), 0o755) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
            return Err(last_err("mkdir", &path));
        }
        // SAFETY: cur is an open directory, n a valid name; relative to cur, never by path.
        let fd = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                n.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(Error::PolicyViolation(format!(
                "{} passes through a link or a file ({name:?})",
                dir.display()
            )));
        }
        // SAFETY: fd was just opened and is owned here.
        cur = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Ok(cur)
}

fn split(path: &Path) -> Result<(&Path, CString)> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::InvalidArgument(format!("{} has no parent", path.display())))?;
    let name = path
        .file_name()
        .ok_or_else(|| Error::InvalidArgument(format!("{} has no file name", path.display())))?;
    Ok((parent, cstr(name)?))
}

/// Remove `name` in `dir` if it is a regular file or a link (the link itself); anything else is
/// refused. A missing entry is fine.
fn unlink_leftover(dir: &OwnedFd, name: &CString, shown: &Path) -> Result<()> {
    // SAFETY: zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir is open, name valid, st a valid out pointer.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Ok(());
    }
    let kind = st.st_mode & libc::S_IFMT;
    if kind != libc::S_IFREG && kind != libc::S_IFLNK {
        return Err(Error::PolicyViolation(format!(
            "{} exists and is neither a file nor a link",
            shown.display()
        )));
    }
    // SAFETY: dir is open, name valid; unlinkat removes a link itself, never its target.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(last_err("unlink", shown));
    }
    Ok(())
}

/// Remove `name` in the open directory `dir` if it is a regular file or a link (the link itself,
/// never its target); anything else is refused. A missing entry is fine.
pub fn unlink_in(dir: &OwnedFd, name: &str, shown: &Path) -> Result<()> {
    unlink_leftover(dir, &cstr(std::ffi::OsStr::new(name))?, shown)
}

/// Remove the entry `name` of the open directory `dir`, a whole tree if it is a directory, without
/// ever following a link (each level opened `O_NOFOLLOW` relative to its parent; links and files
/// are unlinked themselves). Depth is bounded (one descriptor per level; the soft open-file
/// limit is 256).
pub fn remove_tree_at(dir: &OwnedFd, name: &std::ffi::OsStr, shown: &Path) -> Result<()> {
    remove_tree_rec(dir, &cstr(name)?, shown, 0)
}

fn remove_tree_rec(dir: &OwnedFd, name: &CString, shown: &Path, depth: u32) -> Result<()> {
    if depth > 96 {
        return Err(Error::PolicyViolation(format!(
            "{} is too deep",
            shown.display()
        )));
    }
    // SAFETY: dir is open, name valid.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENOENT) => Ok(()),
            // a file or a link: removed itself
            Some(libc::ENOTDIR) | Some(libc::ELOOP) => {
                // SAFETY: dir is open, name valid; unlinkat never follows.
                if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                    Err(last_err("unlink", shown))
                } else {
                    Ok(())
                }
            }
            _ => Err(Error::io_path("open", shown, e)),
        };
    }
    // SAFETY: fd was just opened and is owned here.
    let sub = unsafe { OwnedFd::from_raw_fd(fd) };
    let names = list_at(&sub, shown)?;
    for n in names {
        remove_tree_rec(&sub, &n, shown, depth + 1)?;
    }
    // SAFETY: dir is open, name valid.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        return Err(last_err("rmdir", shown));
    }
    Ok(())
}

/// Whether the open directory `dir` holds a regular file anywhere below it (links are not
/// followed; each level is opened relative to its parent). Depth is bounded.
pub fn has_files_at(dir: &OwnedFd, shown: &Path) -> Result<bool> {
    has_files_rec(dir, shown, 0)
}

fn has_files_rec(dir: &OwnedFd, shown: &Path, depth: u32) -> Result<bool> {
    if depth > 96 {
        return Err(Error::PolicyViolation(format!(
            "{} is too deep",
            shown.display()
        )));
    }
    for n in list_at(dir, shown)? {
        // SAFETY: zeroed stat is a valid out buffer; dir open; n valid.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir` is open, `n` NUL-terminated, `st` a local out-buffer
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                n.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            continue;
        }
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => return Ok(true),
            libc::S_IFDIR => {
                // SAFETY: dir open, n valid.
                let fd = unsafe {
                    libc::openat(
                        dir.as_raw_fd(),
                        n.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    continue;
                }
                // SAFETY: fd was just opened and is owned here.
                let sub = unsafe { OwnedFd::from_raw_fd(fd) };
                if has_files_rec(&sub, shown, depth + 1)? {
                    return Ok(true);
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

/// Open the subdirectory `name` of the open directory `dir` without following a link.
pub fn open_sub(dir: &OwnedFd, name: &std::ffi::OsStr, shown: &Path) -> Result<Option<OwnedFd>> {
    let n = cstr(name)?;
    // SAFETY: dir open, n valid.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            n.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENOENT) | Some(libc::ENOTDIR) | Some(libc::ELOOP) => Ok(None),
            _ => Err(Error::io_path("open", shown, e)),
        };
    }
    // SAFETY: fd was just opened and is owned here.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// The names in the open directory `dir` (without `.` and `..`).
pub(crate) fn list_at(dir: &OwnedFd, shown: &Path) -> Result<Vec<CString>> {
    list_at_max(dir, shown, usize::MAX)
}

/// `list_at`, reading no more than `max` names: a guest directory with millions of entries
/// costs the controller `max` names, not all of them.
pub(crate) fn list_at_max(dir: &OwnedFd, shown: &Path, max: usize) -> Result<Vec<CString>> {
    // fdopendir takes ownership of its descriptor: give it a duplicate.
    // SAFETY: dir is open.
    let dup = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(last_err("dup", shown));
    }
    // SAFETY: dup is an open directory descriptor, owned by the DIR from here on.
    let d = unsafe { libc::fdopendir(dup) };
    if d.is_null() {
        // SAFETY: dup is still ours when fdopendir fails.
        unsafe { libc::close(dup) };
        return Err(last_err("opendir", shown));
    }
    // the duplicate shares the original's offset: start from the beginning
    // SAFETY: d is a valid DIR*.
    unsafe { libc::rewinddir(d) };
    let mut out = Vec::new();
    while out.len() < max {
        // readdir returns NULL both at the end and on an error: errno tells them apart
        // SAFETY: __error() is this thread's errno; d is a valid DIR*.
        let e = unsafe {
            *libc::__error() = 0;
            libc::readdir(d)
        };
        if e.is_null() {
            // SAFETY: as above.
            let errno = unsafe { *libc::__error() };
            if errno != 0 {
                // SAFETY: d is valid and closed once.
                unsafe { libc::closedir(d) };
                return Err(Error::io_path(
                    "read directory",
                    shown,
                    std::io::Error::from_raw_os_error(errno),
                ));
            }
            break;
        }
        // SAFETY: d_name is NUL-terminated within the dirent.
        let n = unsafe { std::ffi::CStr::from_ptr((*e).d_name.as_ptr()) };
        if n.to_bytes() != b"." && n.to_bytes() != b".." {
            out.push(n.to_owned());
        }
    }
    // SAFETY: d is valid and closed once.
    unsafe { libc::closedir(d) };
    Ok(out)
}

/// Move the trusted `src` (a controller-made directory or file outside every environment, on the
/// same volume) to `path` below `root`, replacing what is there (removed without following
/// links). The move is one rename into a directory opened without following links.
pub fn move_into(root: &Path, src: &Path, path: &Path) -> Result<()> {
    let (parent, name) = split(path)?;
    let dir = open_dir(root, parent)?;
    remove_tree_at(&dir, std::ffi::OsStr::from_bytes(name.as_bytes()), path)?;
    let s = cstr(src.as_os_str())?;
    // SAFETY: s is a valid path, dir open, name valid.
    if unsafe { libc::renameat(libc::AT_FDCWD, s.as_ptr(), dir.as_raw_fd(), name.as_ptr()) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EXDEV) {
            return Err(Error::InvalidArgument(format!(
                "{} is on another volume than VMMate's data folder: installing there is not supported",
                path.display()
            )));
        }
        return Err(Error::io_path("move into", path, e));
    }
    Ok(())
}

std::thread_local! {
    static DEFERRED_FULL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, this thread's atomic writes ([`write_atomic`], [`copy_into`]) end with a
/// plain `fsync` (the data leaves the OS for the drive) instead of `F_FULLFSYNC` (which also
/// flushes the drive's own cache: 3 ms each on a quiet M2, more under I/O load). For a burst
/// of writes that a later full sync makes durable together: `env_create`/`env_reset` write
/// ~20 files into the new prefix before the environment's record, whose `write_durable`
/// (`F_FULLFSYNC` of the record and its directory) flushes the drive cache with everything
/// written before it; a new environment without its record is never used, and a reset cut
/// short by a power loss was never durable before either (its discard and re-clone). What it changes is
/// only when the bytes reach the medium, never what is written or where (the rename stays
/// atomic). Nested guards keep the outer setting.
pub struct DeferFullSync {
    prev: bool,
    /// not Send: the guard restores its own thread's setting
    _thread: std::marker::PhantomData<*const ()>,
}

impl DeferFullSync {
    #[allow(
        clippy::new_without_default,
        reason = "new() is a guard with a side effect (defers full syncs on this thread); a Default would hide that"
    )]
    pub fn new() -> Self {
        let prev = DEFERRED_FULL_SYNC.with(|c| c.replace(true));
        Self {
            prev,
            _thread: std::marker::PhantomData,
        }
    }
}

impl Drop for DeferFullSync {
    fn drop(&mut self) {
        DEFERRED_FULL_SYNC.with(|c| c.set(self.prev));
    }
}

/// The sync an atomic write ends with (see [`DeferFullSync`]).
fn sync_written(f: &std::fs::File) -> std::io::Result<()> {
    if DEFERRED_FULL_SYNC.with(|c| c.get()) {
        // SAFETY: fsync on an open descriptor of ours.
        if unsafe { libc::fsync(f.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    } else {
        f.sync_all()
    }
}

/// Write `bytes` to `path` (below `root`) atomically: a temporary next to it, created
/// `O_EXCL | O_NOFOLLOW`, fsync'd, then renamed over `path` within the same directory.
pub fn write_atomic(root: &Path, path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    write_atomic_with(root, path, mode, |f| f.write_all(bytes))
}

/// [`write_atomic`] with the content produced by `fill` into the temporary file.
pub fn write_atomic_with(
    root: &Path,
    path: &Path,
    mode: u32,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<()> {
    let (parent, _) = split(path)?;
    let dir = open_dir(root, parent)?;
    write_atomic_at(&dir, path, mode, fill)
}

/// [`write_atomic_with`] into the open directory `dir` (the parent of `path`, which only names
/// the file and the error messages): nothing is resolved by path.
pub fn write_atomic_at(
    dir: &OwnedFd,
    path: &Path,
    mode: u32,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<()> {
    let (parent, name) = split(path)?;
    let mut tmp_name = name.as_bytes().to_vec();
    tmp_name.extend_from_slice(b".vmmate-tmp");
    let tmp = CString::new(tmp_name).map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    let shown_tmp = parent.join(std::ffi::OsStr::from_bytes(tmp.as_bytes()));
    unlink_leftover(dir, &tmp, &shown_tmp)?;
    // SAFETY: dir is open, tmp valid; O_EXCL|O_NOFOLLOW never opens an existing entry or a link.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(last_err("create", &shown_tmp));
    }
    // SAFETY: fd was just opened and is owned by the File.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    // exactly `mode`, whatever the process umask (fchmod on our fd: no path to redirect; the
    // umask is process-wide and the egress broker's bind narrows it for a moment)
    let done = {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(mode))
    }
    .and_then(|()| fill(&mut f))
    .and_then(|()| sync_written(&f));
    drop(f);
    let fail = |e: Error| {
        // SAFETY: dir is open, tmp valid; removes our own temporary (or a link put there since).
        unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
        e
    };
    done.map_err(|e| fail(Error::io_path("write", &shown_tmp, e)))?;
    // The destination must not be a directory (rename would fail anyway); a link there is
    // replaced, not followed.
    // SAFETY: dir is open; both names valid and in the same directory.
    if unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            dir.as_raw_fd(),
            name.as_ptr(),
        )
    } != 0
    {
        let e = last_err("rename to", path);
        return Err(fail(e));
    }
    // SAFETY: dir is open.
    unsafe { libc::fsync(dir.as_raw_fd()) };
    Ok(())
}

/// Make `path` (below `root`, its directories created as by [`create_dir_all`]) a symlink to
/// `target`: nothing happens when it already is one with that text (false); otherwise a link made
/// under a temporary name is renamed over it (a file or link there is replaced, never followed; a
/// directory there is an error). True when the link was made or changed. The controller chooses
/// `target`; nothing is read through it.
pub fn symlink_atomic(root: &Path, path: &Path, target: &Path) -> Result<bool> {
    let (parent, name) = split(path)?;
    let dir = create_dir_all(root, parent)?;
    let want = cstr(target.as_os_str())?;
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: dir is open, name valid, buf valid for buf.len() bytes.
    let n = unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n >= 0 && &buf[..n as usize] == want.as_bytes() {
        return Ok(false);
    }
    let mut tmp_name = name.as_bytes().to_vec();
    tmp_name.extend_from_slice(b".vmmate-tmp");
    let tmp = CString::new(tmp_name).map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    let shown_tmp = parent.join(std::ffi::OsStr::from_bytes(tmp.as_bytes()));
    unlink_leftover(&dir, &tmp, &shown_tmp)?;
    // SAFETY: dir is open; want and tmp are valid C strings.
    if unsafe { libc::symlinkat(want.as_ptr(), dir.as_raw_fd(), tmp.as_ptr()) } != 0 {
        return Err(last_err("symlink", &shown_tmp));
    }
    // SAFETY: dir is open; both names valid and in the same directory (rename replaces a link
    // or file at `name`, never follows it).
    if unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            dir.as_raw_fd(),
            name.as_ptr(),
        )
    } != 0
    {
        let e = last_err("rename to", path);
        // SAFETY: dir is open, tmp valid; removes our own temporary link.
        unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
        return Err(e);
    }
    Ok(true)
}

/// Copy the trusted host file `src` (the controller's own: an engine or vmmate file) to `path`
/// below `root`, atomically and without following links in the environment.
pub fn copy_into(root: &Path, src: &Path, path: &Path, mode: u32) -> Result<()> {
    let mut from = std::fs::File::open(src).map_err(|e| Error::io_path("open", src, e))?;
    write_atomic_with(root, path, mode, |f| {
        std::io::copy(&mut from, f).map(|_| ())
    })
}

/// Read `path` (below `root`): opened `O_NOFOLLOW` relative to its directory, a regular file
/// (checked on the open descriptor), at most `cap` bytes or an error.
pub fn read_capped(root: &Path, path: &Path, cap: u64) -> Result<Vec<u8>> {
    read_capped_links(root, path, cap, false).map(|(b, _)| b)
}

/// [`read_capped`], and the file must have no other name (`st_nlink` 1, checked on the open
/// descriptor): a hard link elsewhere would be a second path to the same bytes, one the
/// sandbox's path rules may let a guest write.
pub fn read_capped_one_link(root: &Path, path: &Path, cap: u64) -> Result<Vec<u8>> {
    read_capped_links(root, path, cap, true).map(|(b, _)| b)
}

/// [`read_capped_one_link`], with the metadata of the descriptor the bytes were read from (its
/// modification time, never a second look by path).
pub fn read_capped_one_link_stat(
    root: &Path,
    path: &Path,
    cap: u64,
) -> Result<(Vec<u8>, std::fs::Metadata)> {
    read_capped_links(root, path, cap, true)
}

/// What `path` (below `root`) is, without following a link: from `root` (opened as [`open_dir`]
/// does) each component is looked at with `fstatat(AT_SYMLINK_NOFOLLOW)` on the directory
/// before it and entered with `openat(O_NOFOLLOW | O_DIRECTORY)`. A link on the way is refused;
/// the last component's link is answered as a link. None when it does not exist, or a component
/// on its way does not or is not a directory (a file where a folder should be).
pub fn stat_at(root: &Path, path: &Path) -> Result<Option<libc::stat>> {
    let rel = path.strip_prefix(root).map_err(|_| {
        Error::PolicyViolation(format!("{} is outside {}", path.display(), root.display()))
    })?;
    let mut dir = open_dir(root, root)?;
    let mut comps = rel.components().peekable();
    // SAFETY: zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    while let Some(c) = comps.next() {
        let Component::Normal(name) = c else {
            return Err(Error::PolicyViolation(format!(
                "{} has a `..` or root component",
                path.display()
            )));
        };
        let n = cstr(name)?;
        // SAFETY: dir is an open directory, n NUL-terminated, st a local out-buffer.
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                n.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            return Err(Error::io_path("stat", path, e));
        }
        if comps.peek().is_none() {
            return Ok(Some(st));
        }
        match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {}
            libc::S_IFLNK => {
                return Err(Error::PolicyViolation(format!(
                    "{} passes through a link ({name:?})",
                    path.display()
                )));
            }
            _ => return Ok(None),
        }
        // SAFETY: dir is an open directory, n a valid name.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                n.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ENOENT) | Some(libc::ENOTDIR) => Ok(None),
                Some(libc::ELOOP) => Err(Error::PolicyViolation(format!(
                    "{} passes through a link ({name:?})",
                    path.display()
                ))),
                _ => Err(Error::io_path("open", path, e)),
            };
        }
        // SAFETY: fd was just opened and is owned here.
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    // `path` is `root` itself
    // SAFETY: dir is open, st a local out-buffer.
    if unsafe { libc::fstat(dir.as_raw_fd(), &mut st) } != 0 {
        return Err(last_err("stat", path));
    }
    Ok(Some(st))
}

fn read_capped_links(
    root: &Path,
    path: &Path,
    cap: u64,
    one_link: bool,
) -> Result<(Vec<u8>, std::fs::Metadata)> {
    let (parent, name) = split(path)?;
    let dir = open_dir(root, parent)?;
    // SAFETY: dir is open, name valid. O_NONBLOCK: a FIFO planted there cannot block the open.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(last_err("open", path));
    }
    // SAFETY: fd was just opened and is owned by the File.
    let f = unsafe { std::fs::File::from_raw_fd(fd) };
    let m = f.metadata().map_err(|e| Error::io_path("stat", path, e))?;
    if !m.file_type().is_file() {
        return Err(Error::PolicyViolation(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let links = std::os::unix::fs::MetadataExt::nlink(&m);
    if one_link && links != 1 {
        return Err(Error::PolicyViolation(format!(
            "{} has {links} names (hard links)",
            path.display()
        )));
    }
    if m.len() > cap {
        return Err(Error::DiskQuota(format!(
            "{} is {} bytes (cap {cap})",
            path.display(),
            m.len()
        )));
    }
    let mut buf = Vec::with_capacity(m.len() as usize);
    f.take(cap + 1)
        .read_to_end(&mut buf)
        .map_err(|e| Error::io_path("read", path, e))?;
    if buf.len() as u64 > cap {
        return Err(Error::DiskQuota(format!(
            "{} grew past {cap} bytes",
            path.display()
        )));
    }
    Ok((buf, m))
}

/// Open `path` (below `root`) for reading: the directories without following links, the file
/// `O_NOFOLLOW | O_NONBLOCK`, and only a regular file (for streaming readers, e.g. hashing).
pub fn open_file(root: &Path, path: &Path) -> Result<std::fs::File> {
    let (parent, name) = split(path)?;
    let dir = open_dir(root, parent)?;
    // SAFETY: dir is open, name valid.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(last_err("open", path));
    }
    // SAFETY: fd was just opened and is owned by the File.
    let f = unsafe { std::fs::File::from_raw_fd(fd) };
    let m = f.metadata().map_err(|e| Error::io_path("stat", path, e))?;
    if !m.file_type().is_file() {
        return Err(Error::PolicyViolation(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(f)
}

/// [`read_capped`] as UTF-8 (lossy).
pub fn read_to_string_capped(root: &Path, path: &Path, cap: u64) -> Result<String> {
    Ok(String::from_utf8_lossy(&read_capped(root, path, cap)?).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(tag: &str) -> std::path::PathBuf {
        let r = std::env::temp_dir().join(format!("vmm-guestfs-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(r.join("env/sub")).unwrap();
        std::fs::create_dir_all(r.join("outside")).unwrap();
        std::fs::canonicalize(&r).unwrap()
    }

    /// `stat_at` never looks through a link: a link leaf is answered as a link, a link parent
    /// (or a path outside the root) is refused, a missing name or directory is None. (Moved from
    /// runtime.rs `symlinked_component_is_refused`, whose path walk collect no longer uses.)
    #[test]
    fn stat_at_never_follows_a_link() {
        let r = root("statat");
        let env = r.join("env");
        std::fs::create_dir_all(env.join("a")).unwrap();
        std::fs::write(env.join("a/f"), b"x").unwrap();
        std::os::unix::fs::symlink("/etc", env.join("link")).unwrap();
        std::os::unix::fs::symlink(env.join("a/f"), env.join("a/leaf")).unwrap();
        assert!(stat_at(&env, &env.join("a/file")).unwrap().is_none());
        assert!(stat_at(&env, &env.join("nope/file")).unwrap().is_none());
        // a file where a folder should be: not found, as before
        assert!(stat_at(&env, &env.join("a/f/g")).unwrap().is_none());
        let kind = |p: &str| stat_at(&env, &env.join(p)).unwrap().unwrap().st_mode & libc::S_IFMT;
        assert_eq!(kind("a/f"), libc::S_IFREG);
        assert_eq!(kind("a"), libc::S_IFDIR);
        assert_eq!(kind("a/leaf"), libc::S_IFLNK);
        assert!(stat_at(&env, &env.join("link/hosts")).is_err());
        assert!(stat_at(&env, Path::new("/etc/hosts")).is_err());
        // a parent swapped for a link after a look: the next look and the read both refuse it
        assert!(stat_at(&env, &env.join("a/f")).unwrap().is_some());
        std::fs::rename(env.join("a"), r.join("outside/a")).unwrap();
        std::os::unix::fs::symlink(r.join("outside/a"), env.join("a")).unwrap();
        assert!(stat_at(&env, &env.join("a/f")).is_err());
        assert!(read_capped_one_link_stat(&env, &env.join("a/f"), 16).is_err());
        let _ = std::fs::remove_dir_all(&r);
    }

    /// The bytes and the time come from the same descriptor.
    #[test]
    fn read_capped_one_link_stat_returns_the_descriptors_metadata() {
        let r = root("readstat");
        let env = r.join("env");
        std::fs::write(env.join("sub/f"), b"hello").unwrap();
        let (b, m) = read_capped_one_link_stat(&env, &env.join("sub/f"), 16).unwrap();
        assert_eq!(b, b"hello");
        assert_eq!(m.len(), 5);
        assert!(m.is_file());
        assert_eq!(
            m.modified().unwrap(),
            std::fs::metadata(env.join("sub/f"))
                .unwrap()
                .modified()
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(&r);
    }

    /// The deferred sync is this thread's and scoped: nested guards restore the outer setting,
    /// another thread keeps the full sync, and writes under it land the same.
    #[test]
    fn deferred_full_sync_is_scoped_to_the_thread() {
        let on = || DEFERRED_FULL_SYNC.with(|c| c.get());
        assert!(!on());
        {
            let _a = DeferFullSync::new();
            assert!(on());
            {
                let _b = DeferFullSync::new();
                assert!(on());
            }
            assert!(on(), "the outer guard still holds");
            assert!(
                !std::thread::spawn(on).join().unwrap(),
                "other threads sync fully"
            );
            let r = root("defer");
            let env = r.join("env");
            write_atomic(&env, &env.join("sub/f"), b"abc", 0o600).unwrap();
            assert_eq!(std::fs::read(env.join("sub/f")).unwrap(), b"abc");
            let _ = std::fs::remove_dir_all(&r);
        }
        assert!(!on());
    }

    #[test]
    fn listings_stop_at_their_cap() {
        let r = root("listmax");
        let env = r.join("env");
        for i in 0..10 {
            std::fs::write(env.join(format!("f{i}")), b"").unwrap();
        }
        let d = open_dir(&r, &env).unwrap();
        assert_eq!(list_at(&d, &env).unwrap().len(), 11, "10 files and sub");
        assert_eq!(list_at_max(&d, &env, 3).unwrap().len(), 3);
        assert_eq!(list_at_max(&d, &env, 0).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_planted_tmp_link_is_replaced_not_followed() {
        let r = root("tmp");
        let env = r.join("env");
        let victim = r.join("outside/victim");
        std::fs::write(&victim, b"untouched").unwrap();
        std::os::unix::fs::symlink(&victim, env.join("system.reg.vmmate-tmp")).unwrap();
        write_atomic(&env, &env.join("system.reg"), b"REG", 0o644).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(std::fs::read(env.join("system.reg")).unwrap(), b"REG");
        assert!(std::fs::symlink_metadata(env.join("system.reg.vmmate-tmp")).is_err());
        // the destination itself a link: replaced by the file, the target untouched
        std::fs::remove_file(env.join("system.reg")).unwrap();
        std::os::unix::fs::symlink(&victim, env.join("system.reg")).unwrap();
        write_atomic(&env, &env.join("system.reg"), b"REG2", 0o644).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert!(
            std::fs::symlink_metadata(env.join("system.reg"))
                .unwrap()
                .is_file()
        );
        // a directory at the tmp name: refused, nothing written
        std::fs::create_dir(env.join("user.reg.vmmate-tmp")).unwrap();
        assert!(write_atomic(&env, &env.join("user.reg"), b"x", 0o644).is_err());
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn a_linked_parent_is_refused() {
        let r = root("parent");
        let env = r.join("env");
        std::os::unix::fs::symlink(r.join("outside"), env.join("drive_c")).unwrap();
        let p = env.join("drive_c/x.txt");
        assert!(matches!(
            write_atomic(&env, &p, b"x", 0o644),
            Err(Error::PolicyViolation(_))
        ));
        assert!(!r.join("outside/x.txt").exists());
        assert!(matches!(
            read_capped(&env, &p, 10),
            Err(Error::PolicyViolation(_))
        ));
        assert!(create_dir_all(&env, &env.join("drive_c/y")).is_err());
        assert!(!r.join("outside/y").exists());
        assert!(open_dir(&env, &env.join("sub/../..")).is_err());
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn move_and_remove_never_follow_links() {
        let r = root("move");
        let env = r.join("env");
        let victim_dir = r.join("outside/keep");
        std::fs::create_dir_all(&victim_dir).unwrap();
        std::fs::write(victim_dir.join("f"), b"keep").unwrap();
        // an existing install with a link inside it to a host folder: removed, the host folder kept
        std::fs::create_dir_all(env.join("dst/sub")).unwrap();
        std::os::unix::fs::symlink(&victim_dir, env.join("dst/sub/l")).unwrap();
        let staging = r.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("new"), b"n").unwrap();
        move_into(&env, &staging, &env.join("dst")).unwrap();
        assert_eq!(std::fs::read(victim_dir.join("f")).unwrap(), b"keep");
        assert_eq!(std::fs::read(env.join("dst/new")).unwrap(), b"n");
        // a link at the destination: replaced, its target kept
        std::fs::remove_dir_all(env.join("dst")).unwrap();
        std::os::unix::fs::symlink(&victim_dir, env.join("dst")).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        move_into(&env, &staging, &env.join("dst")).unwrap();
        assert!(victim_dir.join("f").exists());
        assert!(std::fs::symlink_metadata(env.join("dst")).unwrap().is_dir());
        // the environment root itself a link: refused
        std::fs::rename(&env, r.join("env-real")).unwrap();
        std::os::unix::fs::symlink(r.join("outside"), &env).unwrap();
        assert!(matches!(
            write_atomic(&env, &env.join("x"), b"x", 0o644),
            Err(Error::PolicyViolation(_))
        ));
        assert!(!r.join("outside/x").exists());
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn reads_refuse_links_fifos_and_big_files() {
        let r = root("read");
        let env = r.join("env");
        std::fs::write(r.join("outside/secret"), b"s").unwrap();
        std::os::unix::fs::symlink(r.join("outside/secret"), env.join("l")).unwrap();
        assert!(read_capped(&env, &env.join("l"), 10).is_err());
        let fifo = cstr(env.join("f").as_os_str()).unwrap();
        // SAFETY: valid path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        assert!(read_capped(&env, &env.join("f"), 10).is_err());
        std::fs::write(env.join("big"), vec![0u8; 100]).unwrap();
        assert!(matches!(
            read_capped(&env, &env.join("big"), 10),
            Err(Error::DiskQuota(_))
        ));
        assert_eq!(read_capped(&env, &env.join("big"), 100).unwrap().len(), 100);
        let d = create_dir_all(&env, &env.join("a/b/c"));
        assert!(d.is_ok() && env.join("a/b/c").is_dir());
        copy_into(
            &env,
            &r.join("outside/secret"),
            &env.join("a/b/c/copy"),
            0o644,
        )
        .unwrap();
        assert_eq!(std::fs::read(env.join("a/b/c/copy")).unwrap(), b"s");
        std::fs::remove_dir_all(&r).unwrap();
    }
}
