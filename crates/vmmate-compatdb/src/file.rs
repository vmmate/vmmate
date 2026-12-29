//! Check a file on disk: read its start (bounded), hash it when it is not huge, inspect, answer.

use std::io::Read;
use std::path::Path;

use serde::Serialize;
use vmmate_crypto::hash::{Alg, Hasher};

use crate::db::Db;
use crate::inspect::{Facts, inspect};
use crate::predict::{Answer, Query, verdict};

/// Bytes of the file inspected (headers, import tables, version resource and an installer's stub
/// and overlay header all sit near the start).
pub const HEAD_MAX: usize = 64 << 20;
/// Largest file hashed (to match the exact installers we tested); bigger ones skip the hash.
pub const HASH_MAX: u64 = 2 << 30;
/// The status bar's cap: the check runs before the install starts, so it stays short.
pub const APP_HASH_MAX: u64 = 512 << 20;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileCheck {
    pub name: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub answer: Answer,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Check what `r` yields (`size`: its length, for the hash cap). The first [`HEAD_MAX`] bytes are
/// inspected; the whole stream is hashed when `size <= HASH_MAX`.
pub fn check_reader(db: &Db, name: &str, size: u64, r: impl Read) -> std::io::Result<FileCheck> {
    check_reader_capped(db, name, size, r, HASH_MAX)
}

/// [`check_reader`] hashing only up to `hash_max` bytes.
pub fn check_reader_capped(
    db: &Db,
    name: &str,
    size: u64,
    r: impl Read,
    hash_max: u64,
) -> std::io::Result<FileCheck> {
    check(db, name, size, r, hash_max, None)
}

/// The check; `whole`: the file itself, for an MSI whose summary lies past the inspected head
/// (many keep their directory at the end).
fn check(
    db: &Db,
    name: &str,
    size: u64,
    mut r: impl Read,
    hash_max: u64,
    whole: Option<&std::fs::File>,
) -> std::io::Result<FileCheck> {
    let hash_max = hash_max.min(HASH_MAX);
    let mut head = Vec::new();
    r.by_ref().take(HEAD_MAX as u64).read_to_end(&mut head)?;
    let sha256 = if size <= hash_max {
        let mut h = Hasher::new(Alg::Sha256);
        h.update(&head);
        let mut buf = vec![0u8; 1 << 20];
        let mut total = head.len() as u64;
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > hash_max {
                // it grew past the cap while being read: no hash rather than a partial one
                break;
            }
            h.update(&buf[..n]);
        }
        let d = h.finish();
        (total <= hash_max).then(|| hex(&d[..32]))
    } else {
        None
    };
    let mut facts: Facts = inspect(&head);
    if let Some(file) = whole
        && size > head.len() as u64
    {
        use std::os::unix::fs::FileExt;
        let mut read_at = |off: u64, buf: &mut [u8]| file.read_exact_at(buf, off).is_ok();
        crate::inspect::msi_from_file(&mut facts, &mut read_at, size);
    }
    let answer = verdict(
        db,
        &Query {
            title: None,
            file_name: Some(name),
            sha256: sha256.as_deref(),
            facts: Some(&facts),
        },
    );
    Ok(FileCheck {
        name: name.to_string(),
        size,
        sha256,
        answer,
    })
}

/// Check the file at `path`: a regular file only, not through a symlink, opened non-blocking (a
/// FIFO or device never hangs the call). Reads only this file (never its folder: no TCC prompt
/// beyond the one file the person chose).
pub fn check_file(db: &Db, path: &Path) -> Result<FileCheck, String> {
    check_file_capped(db, path, HASH_MAX)
}

/// [`check_file`] hashing only files up to `hash_max` bytes.
pub fn check_file_capped(db: &Db, path: &Path, hash_max: u64) -> Result<FileCheck, String> {
    let f = open_plain(path)?;
    check_open(db, path, f, hash_max)
}

/// The error text of a check `stop` ended ([`check_file_until`]).
pub const STOPPED: &str = "check stopped";

/// [`check_file_capped`] that ends early once `stop()` says so (checked before every read of at
/// most 1 MiB), with `Err(`[`STOPPED`]`)`: a cancelled check stops reading and hashing at once.
pub fn check_file_until(
    db: &Db,
    path: &Path,
    hash_max: u64,
    stop: &dyn Fn() -> bool,
) -> Result<FileCheck, String> {
    if stop() {
        return Err(STOPPED.into());
    }
    let f = open_plain(path)?;
    check_open_until(db, path, f, hash_max, stop)
}

/// A reader that fails (not `Interrupted`, which `read_to_end` retries) once `stop()` is true,
/// and reads at most 1 MiB per call so the check comes often.
struct Until<'a, R> {
    r: R,
    stop: &'a dyn Fn() -> bool,
}

impl<R: Read> Read for Until<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if (self.stop)() {
            return Err(std::io::Error::other(STOPPED));
        }
        let n = buf.len().min(1 << 20);
        self.r.read(&mut buf[..n])
    }
}

fn open_plain(path: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Check an already opened file (an agent's, opened through the Mac-file grant check): a
/// regular file only, hashed up to `hash_max` bytes. `path` names it in errors.
pub fn check_opened(
    db: &Db,
    path: &Path,
    f: std::fs::File,
    hash_max: u64,
) -> Result<FileCheck, String> {
    check_open(db, path, f, hash_max)
}

fn check_open(db: &Db, path: &Path, f: std::fs::File, hash_max: u64) -> Result<FileCheck, String> {
    check_open_until(db, path, f, hash_max, &|| false)
}

fn check_open_until(
    db: &Db,
    path: &Path,
    f: std::fs::File,
    hash_max: u64,
    stop: &dyn Fn() -> bool,
) -> Result<FileCheck, String> {
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // pread on a second handle: the stream's own position (the hash) is left alone
    let whole = f
        .try_clone()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    check(
        db,
        &name,
        m.len(),
        Until { r: f, stop },
        hash_max,
        Some(&whole),
    )
    .map_err(|e| {
        if stop() {
            STOPPED.into()
        } else {
            format!("{}: {e}", path.display())
        }
    })
}

/// Positioned reads of an open file.
struct FileAt {
    f: std::fs::File,
    len: u64,
}

impl crate::intel::At for FileAt {
    fn size(&self) -> u64 {
        self.len
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> bool {
        use std::os::unix::fs::FileExt;
        off.checked_add(buf.len() as u64)
            .is_some_and(|end| end <= self.len)
            && self.f.read_exact_at(buf, off).is_ok()
    }
}

/// Installer intel for the file at `path` (the controller's entry point; use it only when
/// [`crate::intel::enabled`]): a regular file only, not through a symlink, opened non-blocking. Reads
/// the first 16 MiB and at most 8 MiB more by position (an InstallShield file table, an MSI's
/// streams); never its folder, never anything else.
pub fn installer_intel_file(path: &Path) -> Result<crate::intel::Intel, String> {
    installer_intel_opened(path, open_plain(path)?)
}

/// [`installer_intel_file`] of a file the caller already opened (`f`; the controller opens a
/// guest file with a walk that follows no link in any folder). `path` names it in
/// errors. Use it only when [`crate::intel::enabled`].
pub fn installer_intel_opened(
    path: &Path,
    f: std::fs::File,
) -> Result<crate::intel::Intel, String> {
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let mut head = Vec::new();
    (&f).take(16 << 20)
        .read_to_end(&mut head)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let at = FileAt { f, len: m.len() };
    Ok(crate::intel::analyze(&head, &at))
}
