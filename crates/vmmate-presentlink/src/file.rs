//! The ack file on disk: written by the presenter, read by the game process, in the frames directory
//! (the guest's own). Both sides go through a directory descriptor opened without following links
//! and open the file with `O_NOFOLLOW`; the reader takes only a regular file of at most
//! [`crate::ACK_MAX_BYTES`] and opens it `O_NONBLOCK` (a FIFO put there cannot block it).

use crate::{ACK_FILE, ACK_MAX_BYTES, ACK_TMP, Ack};
use std::ffi::CString;
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Opens directory `dir` without following a link at its last component.
pub fn open_dir(dir: &Path) -> Result<OwnedFd> {
    let d = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "NUL in path"))?;
    // SAFETY: d is NUL-terminated.
    let fd = unsafe {
        libc::open(
            d.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: a descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn name(n: &str) -> CString {
    CString::new(n).expect("static name")
}

/// Reads the ack in directory `dir` (a descriptor from [`open_dir`]). None: no file, not a regular
/// file, too large, or not an ack. The presenter rewrites the heartbeat in place, so an ack that is
/// not fresh (a read that tore the heartbeat, or ran just before it) is read once more.
pub fn read_ack_at(dir: RawFd) -> Option<Ack> {
    match read_once(dir) {
        Some(a) if !a.fresh(crate::now_ns()) => read_once(dir).or(Some(a)),
        a => a,
    }
}

/// Whether process `pid` (an ack's `presenter_pid`) exists.
pub fn pid_alive(pid: u32) -> bool {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    p > 0
        && (unsafe { libc::kill(p, 0) } == 0
            || Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

fn read_once(dir: RawFd) -> Option<Ack> {
    let n = name(ACK_FILE);
    // SAFETY: a valid directory descriptor and NUL-terminated name.
    let fd = unsafe {
        libc::openat(
            dir,
            n.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: a descriptor we own.
    let f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let m = f.metadata().ok()?;
    if !m.file_type().is_file() || m.len() > ACK_MAX_BYTES as u64 {
        return None;
    }
    let mut buf = vec![0u8; ACK_MAX_BYTES];
    let mut got = 0;
    loop {
        use std::os::unix::fs::FileExt;
        match f.read_at(&mut buf[got..], got as u64) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
        if got == buf.len() {
            break;
        }
    }
    Ack::decode(&buf[..got]).ok()
}

/// Reads the ack in `dir` ([`read_ack_at`]).
pub fn read_ack(dir: &Path) -> Option<Ack> {
    let d = open_dir(dir).ok()?;
    read_ack_at(d.as_raw_fd())
}

/// Writes `ack` into directory `dir`: to [`ACK_TMP`] (mode 0600, never through a link), then renamed
/// over [`ACK_FILE`], so a reader sees the old or the new ack, whole.
pub fn write_ack_at(dir: RawFd, ack: &Ack) -> Result<()> {
    let tmp = name(ACK_TMP);
    let fin = name(ACK_FILE);
    // A link or anything else under the temporary name is removed first (unlinkat never follows).
    // SAFETY: valid descriptor and names.
    unsafe { libc::unlinkat(dir, tmp.as_ptr(), 0) };
    // SAFETY: as above.
    let fd = unsafe {
        libc::openat(
            dir,
            tmp.as_ptr(),
            libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_EXCL
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: a descriptor we own.
    let f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    use std::io::Write;
    (&f).write_all(&ack.encode())?;
    drop(f);
    // SAFETY: valid descriptor and names; renameat replaces a link at the final name, never follows it.
    if unsafe { libc::renameat(dir, tmp.as_ptr(), dir, fin.as_ptr()) } != 0 {
        let e = Error::last_os_error();
        // SAFETY: as above.
        unsafe { libc::unlinkat(dir, tmp.as_ptr(), 0) };
        return Err(e);
    }
    Ok(())
}

/// Removes the ack (the presenter is exiting): the app sees no presenter at once instead of after
/// [`crate::ACK_STALE`].
pub fn remove_ack_at(dir: RawFd) {
    let fin = name(ACK_FILE);
    // SAFETY: valid descriptor and name.
    unsafe { libc::unlinkat(dir, fin.as_ptr(), 0) };
}

/// Rewrites only the heartbeat of the ack in `dir` in place (no directory change: the presenter
/// watches the directory for writes, and a rename every [`crate::HEARTBEAT`] would wake its own
/// relist). Writes only into a regular file with one link, of exactly `len` bytes, that starts with
/// the ack's magic and version, so a link or a file planted under the name is never written into.
/// False: the caller rewrites the whole ack ([`write_ack_at`]).
pub fn write_heartbeat_at(dir: RawFd, len: usize, heartbeat_ns: u64) -> bool {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let fin = name(ACK_FILE);
    // SAFETY: valid descriptor and name.
    let fd = unsafe {
        libc::openat(
            dir,
            fin.as_ptr(),
            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    // SAFETY: a descriptor we own.
    let f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let Ok(m) = f.metadata() else { return false };
    if !m.file_type().is_file() || m.nlink() != 1 || m.len() != len as u64 {
        return false;
    }
    let mut head = [0u8; 8];
    if f.read_exact_at(&mut head, 0).is_err()
        || &head[..4] != crate::ACK_MAGIC
        || head[4..8] != crate::ACK_VERSION.to_le_bytes()
    {
        return false;
    }
    f.write_all_at(&heartbeat_ns.to_le_bytes(), 16).is_ok()
}
