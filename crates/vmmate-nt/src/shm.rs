// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The output files of counters and traces: sparse files mapped shared, written with plain
//! stores, so nothing needs flushing and a crash or `_exit` loses nothing. One file per process,
//! `<dir>/<pid>-<start>.<ext>` (pids repeat over a long run).
//!
//! Both kinds carry a names area (every system call's id and name, written when ntdll.so or
//! win32u.so installs its table) so the readers (scripts/nt-stats.py, scripts/nt-trace.py) need
//! no Wine source.

use core::sync::atomic::{AtomicU32, Ordering};

pub const PAGE: usize = 4096;
/// Bytes of the names area (id u16, length u8, name; packed). Wine's tables hold ~1,800 names
/// of ~22 bytes: 256 KiB leaves room for growth.
pub const NAMES_SIZE: usize = 256 * 1024;
/// Offset of the image name (the Windows main executable, ASCII) in both headers.
pub const IMAGE_OFF: usize = 256;
pub const IMAGE_LEN: usize = 256;

pub struct Mapping {
    pub base: *mut u8,
    pub size: usize,
}

// SAFETY: the mapping is process-wide; every writer follows the per-field rules of its module.
unsafe impl Sync for Mapping {}
// SAFETY: as for Sync above: the mapping lives for the process and its writers follow their
// module's per-field rules, so moving a Mapping to another thread is sound.
unsafe impl Send for Mapping {}

/// Files are at least this long: APFS allocates every block of a file up to ~16 MiB once it is
/// written through a shared mapping (measured on macOS 27.2: a 17 MiB file with one byte
/// written took 17 MiB on disk, a 24 MiB one 16 KiB), so a shorter file would not stay sparse.
pub const SPARSE_MIN: usize = 64 << 20;

/// Creates and maps `<dir>/<pid>-<start>.<ext>` of `size` bytes (sparse: the file is at least
/// [`SPARSE_MIN`] long, the readers use the header's offsets). None on any failure.
pub fn create(dir: &[u8], ext: &[u8], size: usize) -> Option<Mapping> {
    let mut path = [0u8; 700];
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() } as u64;
    let start = crate::mach::now();
    let mut n = 0;
    let mut put = |b: &[u8], n: &mut usize| -> bool {
        if *n + b.len() >= path.len() {
            return false;
        }
        path[*n..*n + b.len()].copy_from_slice(b);
        *n += b.len();
        true
    };
    let mut num = [0u8; 20];
    let ok = put(dir, &mut n)
        && put(b"/", &mut n)
        && put(dec(pid, &mut num), &mut n)
        && put(b"-", &mut n)
        && put(hex(start, &mut num), &mut n)
        && put(b".", &mut n)
        && put(ext, &mut n);
    if !ok {
        return None;
    }
    path[n] = 0;
    // SAFETY: NUL-terminated paths; the fd is closed after mapping.
    unsafe {
        // the directory, best effort (it usually exists): NUL at its end for the call
        path[dir.len()] = 0;
        libc::mkdir(path.as_ptr().cast(), 0o700);
        path[dir.len()] = b'/';
        let fd = libc::open(
            path.as_ptr().cast(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        );
        if fd < 0 {
            return None;
        }
        if libc::ftruncate(fd, size.max(SPARSE_MIN) as libc::off_t) != 0 {
            libc::close(fd);
            return None;
        }
        let p = libc::mmap(
            core::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        libc::close(fd);
        if p == libc::MAP_FAILED {
            return None;
        }
        Some(Mapping {
            base: p.cast(),
            size,
        })
    }
}

impl Mapping {
    /// # Safety
    /// `off` + 4 within the mapping and 4-aligned.
    pub unsafe fn u32_at(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= self.size && off.is_multiple_of(4));
        // SAFETY: the caller guarantees `off + 4 <= size` and 4-byte alignment, so the AtomicU32
        // lies inside the live mapping, which outlives `&self`.
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }

    /// # Safety
    /// The range is within the mapping and not written concurrently.
    pub unsafe fn write(&self, off: usize, b: &[u8]) {
        debug_assert!(off + b.len() <= self.size);
        // SAFETY: the caller guarantees the range is inside the mapping and not written
        // concurrently; `b` is a separate Rust slice, so the regions do not overlap.
        unsafe { core::ptr::copy_nonoverlapping(b.as_ptr(), self.base.add(off), b.len()) };
    }
}

/// Appends `id`'s name to the names area at `names_off` (first u32 = bytes used).
///
/// # Safety
/// `m` holds a names area of NAMES_SIZE bytes at `names_off`.
pub unsafe fn add_name(m: &Mapping, names_off: usize, id: u32, name: &[u8]) {
    let len = name.len().min(255);
    let rec = 3 + len;
    // SAFETY: caller contract; the area's first word is the atomic fill level.
    let used = unsafe { m.u32_at(names_off) };
    let at = used.fetch_add(rec as u32, Ordering::Relaxed) as usize;
    if 4 + at + rec > NAMES_SIZE {
        return;
    }
    let mut hdr = [0u8; 3];
    hdr[..2].copy_from_slice(&(id as u16).to_le_bytes());
    hdr[2] = len as u8;
    // SAFETY: the range [at, at + rec) was reserved by the fetch_add above.
    unsafe {
        m.write(names_off + 4 + at, &hdr);
        m.write(names_off + 4 + at + 3, &name[..len]);
    }
}

/// The image name as ASCII (`?` for anything else), from a NUL-terminated UTF-16 string, last
/// path component only.
pub fn image_ascii(w: &[u16], out: &mut [u8; IMAGE_LEN]) -> usize {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    let w = &w[..end];
    let start = w
        .iter()
        .rposition(|&c| c == b'\\' as u16 || c == b'/' as u16)
        .map_or(0, |i| i + 1);
    let mut n = 0;
    for &c in &w[start..] {
        if n == IMAGE_LEN - 1 {
            break;
        }
        out[n] = if (0x20..0x7f).contains(&c) {
            c as u8
        } else {
            b'?'
        };
        n += 1;
    }
    out[n] = 0;
    n
}

pub fn dec(mut v: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    &buf[i..]
}

pub fn hex(mut v: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b"0123456789abcdef"[(v & 15) as usize];
        v >>= 4;
        if v == 0 {
            break;
        }
    }
    &buf[i..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        let mut b = [0; 20];
        assert_eq!(dec(0, &mut b), b"0");
        assert_eq!(dec(u64::MAX, &mut b), b"18446744073709551615");
        assert_eq!(hex(0xabc, &mut b), b"abc");
    }

    #[test]
    fn image_names() {
        let w: Vec<u16> = "C:\\Program Files\\App\\app\u{e9}.exe\0junk"
            .encode_utf16()
            .collect();
        let mut out = [0; IMAGE_LEN];
        let n = image_ascii(&w, &mut out);
        assert_eq!(&out[..n], b"app?.exe");
    }

    #[test]
    fn files_and_names() {
        let dir = std::env::temp_dir().join(format!("vmmnt-shm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let m = create(dir.to_str().unwrap().as_bytes(), b"test", PAGE + NAMES_SIZE).unwrap();
        // SAFETY: the mapping was created with PAGE + NAMES_SIZE bytes, so a NAMES_SIZE names area
        // lies at PAGE (add_name's contract).
        unsafe {
            add_name(&m, PAGE, 0x31, b"NtQueryPerformanceCounter");
            add_name(&m, PAGE, 0x1005, b"NtUserCallHwnd");
        }
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        {
            use std::os::unix::fs::MetadataExt;
            let md = std::fs::metadata(&files[0]).unwrap();
            assert_eq!(md.len() as usize, SPARSE_MIN);
            assert!(
                md.blocks() * 512 < 4 << 20,
                "not sparse: {} blocks",
                md.blocks()
            );
        }
        let data = std::fs::read(&files[0]).unwrap();
        let used = u32::from_le_bytes(data[PAGE..PAGE + 4].try_into().unwrap()) as usize;
        assert_eq!(used, 3 + 25 + 3 + 14);
        let a = &data[PAGE + 4..];
        assert_eq!(u16::from_le_bytes([a[0], a[1]]), 0x31);
        assert_eq!(&a[3..3 + a[2] as usize], b"NtQueryPerformanceCounter");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
