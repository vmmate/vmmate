//! Reading font files (FONT-1, FONT-2): a regular file of 1 byte to 256 MiB, opened without
//! blocking on a FIFO, read only where the face rules look.
//!
//! The touched ranges are read with `pread` (FONT-2 as amended 11 Nov 2026): the same
//! I/O as a mapping, and a file that shrinks while it is read gives a short read (the file stays
//! in-process) rather than a SIGBUS in the controller (FONT-INV-3).

use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

/// The largest font file read (FONT-1).
pub const MAX_FILE: u64 = 256 << 20;
/// The largest single read.
const MAX_READ: u64 = 16 << 20;

/// Bytes the face rules read.
pub trait Source {
    fn size(&self) -> u64;
    /// `len` bytes at `off`; `None` when they are not all inside the source.
    fn read(&self, off: u64, len: u64) -> Option<Vec<u8>>;
}

impl Source for &[u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read(&self, off: u64, len: u64) -> Option<Vec<u8>> {
        let start = usize::try_from(off).ok()?;
        let end = start.checked_add(usize::try_from(len).ok()?)?;
        self.get(start..end).map(<[u8]>::to_vec)
    }
}

/// An open font file.
pub struct FontFile {
    file: std::fs::File,
    size: u64,
}

/// Why [`FontFile::open`] gave no file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotOpened {
    /// Not a regular file of 1 byte to [`MAX_FILE`], a link, or not there: the file stays
    /// in-process.
    Refused,
    /// The process or system ran out of descriptors: the build is incomplete (degraded).
    Exhausted,
}

impl FontFile {
    /// Open `path` (`follow`: through a link; otherwise a link is refused) when it is a regular
    /// file of 1 byte to [`MAX_FILE`], checked on the open descriptor.
    pub fn open(path: &Path, follow: bool) -> Result<FontFile, NotOpened> {
        let mut flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
        if !follow {
            flags |= libc::O_NOFOLLOW;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .map_err(|e| match e.raw_os_error() {
                Some(libc::EMFILE | libc::ENFILE) => NotOpened::Exhausted,
                _ => NotOpened::Refused,
            })?;
        let m = file.metadata().map_err(|_| NotOpened::Refused)?;
        let size = m.len();
        if m.is_file() && size > 0 && size <= MAX_FILE {
            Ok(FontFile { file, size })
        } else {
            Err(NotOpened::Refused)
        }
    }

    /// The first bytes of the file (fewer when it is shorter).
    pub fn starts_with(&self, magic: &[u8]) -> bool {
        self.read(0, magic.len() as u64).is_some_and(|b| b == magic)
    }
}

impl Source for FontFile {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, off: u64, len: u64) -> Option<Vec<u8>> {
        if len > MAX_READ || off.checked_add(len)? > self.size {
            return None;
        }
        let mut b = vec![0u8; usize::try_from(len).ok()?];
        self.file.read_exact_at(&mut b, off).ok()?;
        Some(b)
    }
}
