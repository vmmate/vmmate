//! The real host's inputs for `helper::Host`: the computer name, the per-prefix local logon key,
//! the clock and the random source.

use crate::crypto::md4;
use crate::helper::Host;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const KEY_FILE: &str = ".vmmate-ntlm-key";
const LOCK_FILE: &str = ".vmmate-ntlm-key.lock";
const KEY_LEN: usize = 32;
/// Key file: the prefix directory's device and inode (8 + 8 bytes, little-endian), then the key.
const FILE_LEN: usize = 16 + KEY_LEN;

#[cfg(target_os = "macos")]
pub fn random(buf: &mut [u8]) {
    // SAFETY: arc4random_buf writes exactly buf.len() bytes into the valid, writable slice.
    unsafe { libc::arc4random_buf(buf.as_mut_ptr().cast(), buf.len()) }
}

/// Non-macOS hosts (Linux crate tests and fuzzing only; the product ships on the Mac).
#[cfg(not(target_os = "macos"))]
pub fn random(buf: &mut [u8]) {
    let mut done = 0;
    while done < buf.len() {
        let rest = &mut buf[done..];
        // SAFETY: getrandom writes at most rest.len() bytes into the valid, writable slice.
        let n = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if n > 0 {
            done += n as usize;
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            panic!("getrandom: {}", std::io::Error::last_os_error());
        }
    }
}

/// Now as a Windows FILETIME (100 ns since 1601-01-01).
pub fn now() -> u64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(d.subsec_nanos() / 100)
}

/// The NetBIOS computer name Windows sees: the environment's VMMATE_HOSTNAME (engine patch 0141 gives Windows the
/// same name), upper case, at most 15 characters; "VMMATE" without one. Never the Mac's host name.
pub fn computer() -> String {
    computer_from(std::env::var("VMMATE_HOSTNAME").ok().as_deref())
}

fn computer_from(v: Option<&str>) -> String {
    let name: String = v
        .unwrap_or("")
        .split('.')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(15)
        .collect::<String>()
        .to_ascii_uppercase();
    if name.is_empty() {
        "VMMATE".into()
    } else {
        name
    }
}

/// The prefix the helper serves: $WINEPREFIX, else Wine's default ~/.wine.
fn prefix() -> Option<PathBuf> {
    match std::env::var_os("WINEPREFIX") {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => std::env::var_os("HOME").map(|h| Path::new(&h).join(".wine")),
    }
}

/// What a key file holds.
enum KeyFile {
    Missing,
    /// Not ours or readable by others: never used, never replaced.
    Untrusted,
    /// Ours (owner, mode 0600, a regular file): the prefix directory it was made for (device, inode) and
    /// the key, or None when its size is not the format's.
    Ours(Option<((u64, u64), [u8; KEY_LEN])>),
}

fn read_key(path: &Path) -> KeyFile {
    let mut f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return KeyFile::Missing,
        Err(_) => return KeyFile::Untrusted,
    };
    let Ok(m) = f.metadata() else {
        return KeyFile::Untrusted;
    };
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !m.is_file() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return KeyFile::Untrusted;
    }
    let mut b = [0u8; FILE_LEN];
    if m.len() != FILE_LEN as u64 || f.read_exact(&mut b).is_err() {
        return KeyFile::Ours(None);
    }
    let dev = u64::from_le_bytes(b[0..8].try_into().unwrap_or_default());
    let ino = u64::from_le_bytes(b[8..16].try_into().unwrap_or_default());
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&b[16..]);
    KeyFile::Ours(Some(((dev, ino), key)))
}

/// Writes a new key for the prefix directory `id` to a temporary file beside `path`; its path.
fn new_key_file(dir: &Path, id: (u64, u64)) -> Option<PathBuf> {
    let mut b = [0u8; FILE_LEN];
    b[0..8].copy_from_slice(&id.0.to_le_bytes());
    b[8..16].copy_from_slice(&id.1.to_le_bytes());
    random(&mut b[16..]);
    let mut n = [0u8; 8];
    random(&mut n);
    let tmp = dir.join(format!(
        "{KEY_FILE}.{}.{:x}",
        std::process::id(),
        u64::from_le_bytes(n)
    ));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| f.write_all(&b).and_then(|_| f.sync_all()))
        .ok()?;
    Some(tmp)
}

/// The prefix's lock file, held (flock, exclusive) while a helper creates or replaces the key: opened without
/// following links or blocking on a FIFO, and only when it is the user's own regular file. Closing it unlocks.
fn lock_dir(dir: &Path) -> Option<fs::File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(LOCK_FILE))
        .ok()?;
    let m = f.metadata().ok()?;
    // SAFETY: getuid has no preconditions.
    if !m.is_file() || m.uid() != unsafe { libc::getuid() } {
        return None;
    }
    // SAFETY: a valid descriptor owned by `f`; flock blocks until no other helper holds the lock.
    (unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&f), libc::LOCK_EX) } == 0).then_some(f)
}

/// The prefix's local logon key, created (mode 0600) on first use. The key file names the prefix directory it was
/// made for (device and inode): a prefix cloned or copied from another (a base, an export, an APFS clone) is a new
/// directory, so its first helper replaces the inherited key and no two environments share one.
/// A key made for this directory is used as read (only a mismatched or missing key is ever written). Creating or
/// replacing one happens under the prefix's lock file and re-checks there, so helpers starting together settle on
/// one key: the one on disk when the lock is released. Stale temporary files of interrupted helpers are removed
/// under the same lock.
pub fn local_key_in(dir: &Path) -> Option<[u8; 16]> {
    let path = dir.join(KEY_FILE);
    let m = fs::metadata(dir).ok().filter(|m| m.is_dir())?;
    let id = (m.dev() as u64, m.ino());
    match read_key(&path) {
        KeyFile::Ours(Some((made_for, key))) if made_for == id => return Some(md4(&key)),
        KeyFile::Untrusted => return None,
        KeyFile::Missing | KeyFile::Ours(_) => {}
    }
    let _lock = lock_dir(dir)?;
    // temporary keys of helpers that died before renaming (all are made under this lock)
    let prefix = format!("{KEY_FILE}.");
    for e in fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name != LOCK_FILE {
            let _ = fs::remove_file(e.path());
        }
    }
    match read_key(&path) {
        // another helper made it while this one waited for the lock
        KeyFile::Ours(Some((made_for, key))) if made_for == id => return Some(md4(&key)),
        KeyFile::Untrusted => return None,
        // missing, inherited from another prefix or an old format: written whole, then renamed in place
        KeyFile::Missing | KeyFile::Ours(_) => {
            let tmp = new_key_file(dir, id)?;
            if fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
                return None;
            }
        }
    }
    match read_key(&path) {
        KeyFile::Ours(Some((made_for, key))) if made_for == id => Some(md4(&key)),
        _ => None,
    }
}

pub fn host() -> Host {
    Host {
        local_key: prefix().and_then(|p| local_key_in(&p)),
        computer: computer(),
        now,
        random,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_key_is_created_once_private_and_stable() {
        let dir = std::env::temp_dir().join(format!("vmmate-ntlm-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = local_key_in(&dir).unwrap();
        assert_eq!(local_key_in(&dir), Some(a));
        let m = fs::metadata(dir.join(KEY_FILE)).unwrap();
        assert_eq!(m.mode() & 0o777, 0o600);
        // a key readable by others is not trusted (and not replaced: the link step refuses)
        fs::set_permissions(
            dir.join(KEY_FILE),
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        )
        .unwrap();
        assert_eq!(local_key_in(&dir), None);
        assert_eq!(local_key_in(&dir.join("missing")), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A prefix cloned or copied with its key file (a base, an export, an APFS clone) gets its own key on first
    /// use; the original keeps its own.
    #[test]
    fn a_cloned_prefix_gets_its_own_key() {
        let root = std::env::temp_dir().join(format!("vmmate-ntlm-clone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (a, b) = (root.join("a"), root.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let ka = local_key_in(&a).unwrap();
        // the clone: the same file in another directory (cp -c keeps content and mode)
        fs::copy(a.join(KEY_FILE), b.join(KEY_FILE)).unwrap();
        fs::set_permissions(
            b.join(KEY_FILE),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        let kb = local_key_in(&b).unwrap();
        assert_ne!(ka, kb);
        assert_eq!(local_key_in(&b), Some(kb));
        assert_eq!(local_key_in(&a), Some(ka));
        // an old-format (32-byte) key of ours is replaced too
        fs::write(b.join(KEY_FILE), [7u8; 32]).unwrap();
        fs::set_permissions(
            b.join(KEY_FILE),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        let kb2 = local_key_in(&b).unwrap();
        assert_ne!(kb2, kb);
        assert_eq!(
            fs::metadata(b.join(KEY_FILE)).unwrap().len(),
            FILE_LEN as u64
        );
        // no temporary files are left behind (the key and the lock file only), and stale ones are removed
        assert_eq!(fs::read_dir(&b).unwrap().count(), 2);
        fs::write(b.join(format!("{KEY_FILE}.1.dead")), [0u8; 4]).unwrap();
        fs::write(b.join(KEY_FILE), [7u8; 32]).unwrap();
        fs::set_permissions(
            b.join(KEY_FILE),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        assert!(local_key_in(&b).is_some());
        assert_eq!(fs::read_dir(&b).unwrap().count(), 2);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Helpers starting together in a fresh clone all end with the one key left on disk.
    #[test]
    fn concurrent_first_helpers_agree() {
        let root = std::env::temp_dir().join(format!("vmmate-ntlm-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for round in 0..20 {
            let (a, b) = (
                root.join(format!("a{round}")),
                root.join(format!("b{round}")),
            );
            fs::create_dir_all(&a).unwrap();
            fs::create_dir_all(&b).unwrap();
            if round % 2 == 0 {
                // a clone with the original's key; odd rounds: no key at all
                local_key_in(&a).unwrap();
                fs::copy(a.join(KEY_FILE), b.join(KEY_FILE)).unwrap();
                fs::set_permissions(
                    b.join(KEY_FILE),
                    std::os::unix::fs::PermissionsExt::from_mode(0o600),
                )
                .unwrap();
            }
            let go = std::sync::Arc::new(std::sync::Barrier::new(12));
            let keys: Vec<_> = (0..12)
                .map(|_| {
                    let (go, b) = (go.clone(), b.clone());
                    std::thread::spawn(move || {
                        go.wait();
                        local_key_in(&b)
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect();
            let on_disk = local_key_in(&b);
            assert!(on_disk.is_some());
            assert!(
                keys.iter().all(|k| *k == on_disk),
                "round {round}: {keys:?}"
            );
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// A FIFO at the key path (or the lock path) never blocks and is never used.
    #[test]
    fn a_fifo_at_the_key_path_is_refused() {
        let dir = std::env::temp_dir().join(format!("vmmate-ntlm-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fifo = std::ffi::CString::new(dir.join(KEY_FILE).into_os_string().into_encoded_bytes())
            .unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(local_key_in(&dir), None);
        fs::remove_file(dir.join(KEY_FILE)).unwrap();
        let fifo =
            std::ffi::CString::new(dir.join(LOCK_FILE).into_os_string().into_encoded_bytes())
                .unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(local_key_in(&dir), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names_and_clock() {
        assert_eq!(computer_from(Some("vmmate-1a2b3c")), "VMMATE-1A2B3C");
        assert_eq!(computer_from(Some("a.b.c")), "A");
        assert_eq!(computer_from(Some("x\u{0}\\y")), "XY");
        assert_eq!(computer_from(Some("0123456789abcdefgh")), "0123456789ABCDE");
        assert_eq!(computer_from(None), "VMMATE");
        // after 2020-01-01 as a FILETIME
        assert!(now() > 132_223_104_000_000_000);
    }
}
