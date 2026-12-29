//! Host-side files below a Wine prefix, never through a link. Everything under the prefix
//! (`drive_c` and below) is writable by the guest, which may plant symlinks and FIFOs and swap
//! any component for a link at any time; a path opened by name would follow them with the
//! person's rights. So each component is opened relative to the previous one's descriptor
//! with `O_NOFOLLOW | O_DIRECTORY`, new files are created `O_EXCL | O_NOFOLLOW` (an
//! existing file or link is left alone), and reads take regular files with one link only,
//! opened `O_NONBLOCK` (a FIFO never blocks). The prefix itself is the controller's and is
//! opened normally.

use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// A file's modification time (seconds, nanoseconds).
pub type Stamp = (i64, i64);

/// One plain path component: no separator, NUL, `.` or `..`.
pub(crate) fn component(c: &str) -> Option<CString> {
    if c.is_empty() || c == "." || c == ".." || c.contains('/') || c.len() > 255 {
        return None;
    }
    CString::new(c).ok()
}

/// `prefix`/`parts`, each part opened without following a link (`create`: missing ones
/// are made first). None: a component is a link or not a directory, or cannot be made.
pub(crate) fn open_dir(prefix: &Path, parts: &[&str], create: bool) -> Option<OwnedFd> {
    let p = CString::new(prefix.as_os_str().as_bytes()).ok()?;
    // SAFETY: p is NUL-terminated; the fd is owned below.
    let fd = unsafe {
        libc::open(
            p.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd was just opened.
    let mut cur = unsafe { OwnedFd::from_raw_fd(fd) };
    for c in parts {
        let name = component(c)?;
        if create {
            // SAFETY: cur is an open directory fd; name is NUL-terminated. mkdirat never
            // follows a link at the last component (EEXIST), and the open below refuses one.
            unsafe { libc::mkdirat(cur.as_raw_fd(), name.as_ptr(), 0o755) };
        }
        // SAFETY: as above; O_NOFOLLOW refuses a link, O_DIRECTORY anything else.
        let fd = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: fd was just opened.
        cur = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Some(cur)
}

/// A new directory `name` in `dir`, opened (None if anything, a link included, is there
/// already, or it cannot be made).
pub(crate) fn make_dir_new(dir: &OwnedFd, name: &str) -> Option<OwnedFd> {
    let name = component(name)?;
    // SAFETY: dir is an open directory fd; name is NUL-terminated. mkdirat fails with
    // EEXIST on anything already there, a link included (never followed).
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o755) } != 0 {
        return None;
    }
    // SAFETY: as above; O_NOFOLLOW refuses a link swapped in since.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    // SAFETY: fd was just opened and is owned here.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The modification time of regular file `name` in `dir` (one link; not followed if a
/// link). None for anything else or an error.
pub(crate) fn stamp(dir: &OwnedFd, name: &str) -> Option<Stamp> {
    let name = component(name)?;
    // SAFETY: an all-zero stat is a valid out buffer for fstatat.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir is an open directory fd; name is NUL-terminated; st is a valid out
    // pointer; AT_SYMLINK_NOFOLLOW stats a link itself.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return None;
    }
    let regular = (st.st_mode as u32 & libc::S_IFMT as u32) == libc::S_IFREG as u32;
    (regular && st.st_nlink as u64 == 1).then_some((st.st_mtime as i64, st.st_mtime_nsec as i64))
}

/// Removes regular file `name` from `dir` if its modification time is still `seen` (a
/// file written since is left alone). A link is never followed: unlinkat removes the name.
pub(crate) fn remove_if_unchanged(dir: &OwnedFd, name: &str, seen: Stamp) -> bool {
    if stamp(dir, name) != Some(seen) {
        return false;
    }
    let Some(name) = component(name) else {
        return false;
    };
    // SAFETY: dir is an open directory fd; name is NUL-terminated.
    unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) == 0 }
}

/// A new file `name` in `dir` (None if anything, a link included, is there already).
pub(crate) fn create_new(dir: &OwnedFd, name: &str) -> Option<File> {
    let name = component(name)?;
    // SAFETY: dir is an open directory fd; name is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    // SAFETY: fd was just opened and is owned here.
    (fd >= 0).then(|| File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Regular file `name` in `dir` (one link, at most `max` bytes): its modification time and
/// bytes. None for a link, FIFO, device, directory, larger file or any error.
pub(crate) fn read_regular(dir: &OwnedFd, name: &str, max: usize) -> Option<(Stamp, Vec<u8>)> {
    let name = component(name)?;
    // SAFETY: dir is an open directory fd; name is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd was just opened and is owned here.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    // SAFETY: an all-zero stat is a valid out buffer for fstat.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: file's fd is open; st is a valid out pointer.
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    let regular = (st.st_mode as u32 & libc::S_IFMT as u32) == libc::S_IFREG as u32;
    if !regular || st.st_nlink as u64 != 1 || st.st_size < 0 || st.st_size as u64 > max as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > max {
        return None;
    }
    Some(((st.st_mtime as i64, st.st_mtime_nsec as i64), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("guestfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn components_are_plain_names() {
        for bad in ["", ".", "..", "a/b", "/", "a\0b"] {
            assert!(component(bad).is_none(), "{bad:?}");
        }
        assert!(component("dump").is_some() && component("g1-f60").is_some());
    }

    #[test]
    fn directories_are_made_and_links_refused() {
        let d = scratch("dirs");
        let dir = open_dir(&d, &["drive_c", "vmmate", "dump"], true).expect("made");
        let mut f = create_new(&dir, "a.raw").expect("new file");
        f.write_all(b"x").unwrap();
        assert!(
            create_new(&dir, "a.raw").is_none(),
            "an existing file is never reopened"
        );
        assert_eq!(
            std::fs::read(d.join("drive_c/vmmate/dump/a.raw")).unwrap(),
            b"x"
        );
        // a linked component, at any depth, refuses the walk
        let outside = scratch("outside");
        std::fs::rename(d.join("drive_c/vmmate/dump"), d.join("drive_c/vmmate/old")).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("drive_c/vmmate/dump")).unwrap();
        assert!(open_dir(&d, &["drive_c", "vmmate", "dump"], true).is_none());
        assert!(open_dir(&d, &["drive_c", "vmmate", "dump", "g1"], true).is_none());
        assert!(
            !outside.join("g1").exists(),
            "nothing made through the link"
        );
        // a link planted as the file name is never followed or replaced
        let dir = open_dir(&d, &["drive_c", "vmmate", "old"], false).unwrap();
        std::os::unix::fs::symlink(outside.join("victim"), d.join("drive_c/vmmate/old/b.raw"))
            .unwrap();
        assert!(create_new(&dir, "b.raw").is_none());
        assert!(!outside.join("victim").exists());
        assert!(open_dir(&d, &["drive_c", ".."], false).is_none());
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn reads_take_small_regular_files_only() {
        let d = scratch("reads");
        let dir = open_dir(&d, &["m"], true).unwrap();
        std::fs::write(d.join("m/gpu-dump"), b"60 0 30\n").unwrap();
        let (stamp, bytes) = read_regular(&dir, "gpu-dump", 4096).expect("regular file");
        assert_eq!(bytes, b"60 0 30\n");
        assert!(stamp.0 > 0);
        std::fs::write(d.join("m/big"), vec![b'1'; 5000]).unwrap();
        assert!(read_regular(&dir, "big", 4096).is_none());
        let secret = d.join("secret");
        std::fs::write(&secret, b"1 0 1").unwrap();
        std::os::unix::fs::symlink(&secret, d.join("m/link")).unwrap();
        assert!(
            read_regular(&dir, "link", 4096).is_none(),
            "a link is not read"
        );
        std::fs::hard_link(&secret, d.join("m/hard")).unwrap();
        assert!(
            read_regular(&dir, "hard", 4096).is_none(),
            "a second link is not read"
        );
        let fifo = CString::new(d.join("m/fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: fifo is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        assert!(
            read_regular(&dir, "fifo", 4096).is_none(),
            "a FIFO neither blocks nor reads"
        );
        assert!(read_regular(&dir, "missing", 4096).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn new_folders_stamps_and_removal() {
        let d = scratch("leaf");
        let dir = open_dir(&d, &["dump"], true).unwrap();
        assert!(make_dir_new(&dir, "g1-f9-p1").is_some());
        assert!(
            make_dir_new(&dir, "g1-f9-p1").is_none(),
            "an existing folder is never reused"
        );
        let outside = scratch("leaf-out");
        std::os::unix::fs::symlink(&outside, d.join("dump/g2")).unwrap();
        assert!(
            make_dir_new(&dir, "g2").is_none(),
            "a link is not a new folder"
        );
        std::fs::write(d.join("dump/gpu-dump"), b"60 0 30\n").unwrap();
        let seen = stamp(&dir, "gpu-dump").expect("regular file");
        assert_eq!(
            Some(seen),
            read_regular(&dir, "gpu-dump", 4096).map(|r| r.0)
        );
        assert!(stamp(&dir, "g2").is_none() && stamp(&dir, "g1-f9-p1").is_none());
        assert!(
            !remove_if_unchanged(&dir, "gpu-dump", (seen.0 - 1, seen.1)),
            "a request written since is kept"
        );
        assert!(remove_if_unchanged(&dir, "gpu-dump", seen));
        assert!(!d.join("dump/gpu-dump").exists());
        std::fs::write(outside.join("victim"), b"x").unwrap();
        std::os::unix::fs::symlink(outside.join("victim"), d.join("dump/req")).unwrap();
        let fake = (0, 0);
        assert!(!remove_if_unchanged(&dir, "req", fake));
        assert!(
            outside.join("victim").exists(),
            "a link's target is never removed"
        );
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
