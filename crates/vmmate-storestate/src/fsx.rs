//! Bounded, symlink-refusing reads under an environment's drive_c. Everything under drive_c is written
//! by Windows programs (guest-controlled): a planted symlink must not make a host-side read leave the
//! root, a FIFO must not block it, and a huge file must not be read whole.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Largest file read (store manifests and VDFs are a few KB; Steam's loginusers.vdf grows per account).
pub const MAX_FILE: u64 = 1 << 20;
/// Most directory entries looked at in one listing.
pub const MAX_ENTRIES: usize = 4096;

/// `rel` under `root` with every component checked: no symlink, no `..`, no absolute part.
/// None when any component is a symlink or missing.
pub fn resolve(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut p = root.to_path_buf();
    if fs::symlink_metadata(&p).ok()?.file_type().is_symlink() {
        return None;
    }
    for part in rel.split(['/', '\\']).filter(|s| !s.is_empty()) {
        let c = Path::new(part).components().next()?;
        if !matches!(c, Component::Normal(_)) || Path::new(part).components().count() != 1 {
            return None;
        }
        p.push(part);
        let md = fs::symlink_metadata(&p).ok()?;
        if md.file_type().is_symlink() {
            return None;
        }
    }
    Some(p)
}

/// A regular file's text (lossy UTF-8; a UTF-16LE file with a BOM is decoded), at most `MAX_FILE` bytes.
pub fn read_text(root: &Path, rel: &str) -> Option<String> {
    read_bytes(root, rel).map(|b| decode(&b))
}

/// A regular file's bytes, at most `MAX_FILE`. The path is checked component by component (`resolve`), then
/// opened without following a final symlink and without blocking on a FIFO, its type and size are taken from
/// the open handle, and the handle's real path must still lie under `root`: a component swapped for a symlink
/// between the check and the open (the client keeps writing while the harness polls) is refused.
pub fn read_bytes(root: &Path, rel: &str) -> Option<Vec<u8>> {
    let p = resolve(root, rel)?;
    let f = open_nofollow(&p)?;
    let md = f.metadata().ok()?;
    if !md.file_type().is_file() || md.len() > MAX_FILE {
        return None;
    }
    let real = fd_path(&f)?;
    if !real.starts_with(fs::canonicalize(root).ok()?) {
        return None;
    }
    let mut buf = Vec::new();
    f.take(MAX_FILE).read_to_end(&mut buf).ok()?;
    Some(buf)
}

#[cfg(unix)]
fn open_nofollow(p: &Path) -> Option<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .ok()
}

#[cfg(not(unix))]
fn open_nofollow(_p: &Path) -> Option<fs::File> {
    None
}

/// The path the kernel has for an open file.
#[cfg(target_os = "macos")]
fn fd_path(f: &fs::File) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes a NUL-terminated path of at most PATH_MAX bytes into buf, which has PATH_MAX
    // bytes; the descriptor is owned by `f` and open for the whole call.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return None;
    }
    let n = buf.iter().position(|&b| b == 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..n])))
}

#[cfg(target_os = "linux")]
fn fd_path(f: &fs::File) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn fd_path(_f: &fs::File) -> Option<PathBuf> {
    None
}

pub fn decode(buf: &[u8]) -> String {
    if let Some(rest) = buf.strip_prefix(&[0xff, 0xfe]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let b = buf.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(buf);
    String::from_utf8_lossy(b).into_owned()
}

/// Whether `rel` is a regular file (no symlink on the way).
pub fn is_file(root: &Path, rel: &str) -> bool {
    resolve(root, rel)
        .and_then(|p| fs::symlink_metadata(p).ok())
        .is_some_and(|m| m.file_type().is_file())
}

/// Entry names of a directory (no symlinks; `dirs`: directories only, else regular files only), sorted,
/// at most `MAX_ENTRIES` looked at.
pub fn list(root: &Path, rel: &str, dirs: bool) -> Vec<String> {
    let Some(p) = resolve(root, rel) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&p) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .take(MAX_ENTRIES)
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type()
                .is_ok_and(|t| !t.is_symlink() && if dirs { t.is_dir() } else { t.is_file() })
        })
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    out.sort();
    out
}

/// Case-insensitive lookup of one entry name in a directory (Windows paths in store files are
/// case-insensitive; the Mac volume usually is too, a Linux test tree is not).
pub fn find_ci(root: &Path, rel_dir: &str, name: &str, dirs: bool) -> Option<String> {
    list(root, rel_dir, dirs)
        .into_iter()
        .find(|n| n.eq_ignore_ascii_case(name))
}

/// A Windows path in a store file (`C:\\Program Files (x86)\\Steam`) as a path relative to drive_c
/// (`Program Files (x86)/Steam`). Other drives and UNC paths: None.
pub fn drive_c_rel(win: &str) -> Option<String> {
    let w = win.replace("\\\\", "\\").replace('/', "\\");
    let rest = w.strip_prefix("C:").or_else(|| w.strip_prefix("c:"))?;
    let parts: Vec<&str> = rest.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.iter().any(|p| *p == ".." || *p == ".") {
        return None;
    }
    Some(parts.join("/"))
}

#[cfg(test)]
pub(crate) fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("storestate-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(test)]
pub(crate) fn put(root: &Path, rel: &str, body: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_symlinks_dotdot_and_big_files() {
        let d = tmp("fsx");
        put(&d, "a/b.txt", b"hi");
        assert_eq!(read_text(&d, "a/b.txt").as_deref(), Some("hi"));
        assert_eq!(read_text(&d, "a\\b.txt").as_deref(), Some("hi"));
        assert!(read_text(&d, "a/../a/b.txt").is_none());
        let outside = tmp("fsx-out");
        put(&outside, "secret.txt", b"s");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, d.join("link")).unwrap();
            assert!(read_text(&d, "link/secret.txt").is_none());
            std::os::unix::fs::symlink(outside.join("secret.txt"), d.join("a/s.txt")).unwrap();
            assert!(read_text(&d, "a/s.txt").is_none());
            assert!(!list(&d, "a", false).contains(&"s.txt".to_string()));
        }
        #[cfg(unix)]
        {
            let fifo = d.join("fifo");
            let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: c is a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert!(
                read_text(&d, "fifo").is_none(),
                "a FIFO is refused without blocking"
            );
        }
        let big = vec![b'x'; (MAX_FILE + 1) as usize];
        put(&d, "big.txt", &big);
        assert!(read_text(&d, "big.txt").is_none());
        assert!(read_text(&d, "a").is_none(), "a directory is not a file");
    }

    #[test]
    fn utf16_bom_and_drive_paths() {
        let mut b = vec![0xff, 0xfe];
        for u in "ok".encode_utf16() {
            b.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode(&b), "ok");
        assert_eq!(decode(b"\xef\xbb\xbfx"), "x");
        assert_eq!(
            drive_c_rel("C:\\\\Program Files (x86)\\\\Steam").as_deref(),
            Some("Program Files (x86)/Steam")
        );
        assert_eq!(drive_c_rel("c:/Games/X").as_deref(), Some("Games/X"));
        assert_eq!(drive_c_rel("D:\\Games"), None);
        assert_eq!(drive_c_rel("C:\\a\\..\\..\\etc"), None);
    }
}
