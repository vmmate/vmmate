// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Shared, page-aligned layouts of PE images whose sections cannot be mapped from the file.
//!
//! Windows maps an image section once and shares its pages between every process that loads
//! it, whatever the file alignment. Wine can only `mmap` a section whose file offset is page
//! aligned; most MSVC binaries use `FileAlignment` 0x200, so Wine `pread`s their sections
//! into private anonymous memory, in every process. VSCodium.exe is 222 MB of such sections,
//! loaded by each of its 7 processes: 1.55 GB of dirty memory.
//!
//! Here the first process that loads such an image writes a *layout* file: each unaligned
//! section's bytes at the file offset equal to its RVA (page aligned), plus a metadata page
//! at offset 0 that identifies the source. Every process (the first one included) then maps
//! the sections from the layout `MAP_PRIVATE`: clean, file-backed, shared pages, copied only
//! where a process writes (relocations, import tables), like on Windows.
//!
//! Cache identity: the source's device, inode, size and modification time plus the exact
//! section list, in both the file name and the metadata page (checked on every open). The
//! cache lives inside the environment (Wine's prefix), which the app can already write: a
//! layout an app forges only changes what that app itself runs. Files are created with a
//! unique temporary name and renamed into place, so concurrent processes never see a partial
//! layout; symlinks are never followed.
//!
//! No `std`: this runs inside ntdll.so (under Wine's virtual mutex, signals blocked), so it
//! uses plain system calls, stack buffers and one `mmap`ed copy buffer.

use core::ptr;

/// Layout page size: the guest (x86) page; section RVAs are multiples of it.
pub const PAGE: u64 = 4096;
/// Images with less unaligned section data than this are left to Wine's `pread` (one file
/// per tiny DLL is not worth it).
pub const MIN_BYTES: u64 = 512 * 1024;
const MAGIC: &[u8; 8] = b"VMMIMG01";
const META_FIXED: usize = 8 + 8 * 6;
/// Sections that fit the metadata page.
pub const MAX_SECTIONS: usize = (PAGE as usize - META_FIXED) / 24;
const COPY_BUF: usize = 1 << 20;
pub(crate) const PATH_MAX: usize = 1024;

/// One section to lay out: `size` bytes of the source at `file_offset` go to `rva`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section {
    pub rva: u64,
    pub file_offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Source {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_ns: i64,
}

/// The metadata page content (first `len` bytes of `buf`).
struct Meta {
    buf: [u8; PAGE as usize],
    len: usize,
}

impl Meta {
    fn new(src: &Source, sections: &[Section]) -> Meta {
        let mut m = Meta {
            buf: [0; PAGE as usize],
            len: 0,
        };
        m.put(MAGIC);
        for v in [
            src.dev,
            src.ino,
            src.size,
            src.mtime as u64,
            src.mtime_ns as u64,
            sections.len() as u64,
        ] {
            m.put(&v.to_le_bytes());
        }
        for s in sections {
            for v in [s.rva, s.file_offset, s.size] {
                m.put(&v.to_le_bytes());
            }
        }
        m
    }
    fn put(&mut self, b: &[u8]) {
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
    }
    fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Whether `sections` are worth and possible to lay out for a source of `src_size` bytes:
/// page-aligned RVAs above the metadata page, no overlap, within the source.
fn usable(sections: &[Section], src_size: u64) -> bool {
    if sections.is_empty() || sections.len() > MAX_SECTIONS {
        return false;
    }
    let mut total = 0u64;
    for (i, s) in sections.iter().enumerate() {
        let (Some(end), Some(fend)) =
            (s.rva.checked_add(s.size), s.file_offset.checked_add(s.size))
        else {
            return false;
        };
        if s.rva % PAGE != 0 || s.rva < PAGE || s.size == 0 || fend > src_size {
            return false;
        }
        if sections[..i]
            .iter()
            .any(|o| o.rva < end && s.rva < o.rva + o.size)
        {
            return false;
        }
        total += s.size;
    }
    total >= MIN_BYTES
}

/// A path being built in a stack buffer, NUL-terminated.
pub(crate) struct CPath {
    buf: [u8; PATH_MAX],
    len: usize,
}

impl CPath {
    pub(crate) fn new(dir: &[u8]) -> Option<CPath> {
        let mut p = CPath {
            buf: [0; PATH_MAX],
            len: 0,
        };
        p.push(dir)?;
        Some(p)
    }
    pub(crate) fn push(&mut self, b: &[u8]) -> Option<()> {
        if b.contains(&0) || self.len + b.len() >= PATH_MAX {
            return None;
        }
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
        self.buf[self.len] = 0;
        Some(())
    }
    pub(crate) fn hex(&mut self, mut v: u64) -> Option<()> {
        let mut digits = [0u8; 16];
        let mut n = 0;
        loop {
            digits[15 - n] = b"0123456789abcdef"[(v & 15) as usize];
            n += 1;
            v >>= 4;
            if v == 0 {
                break;
            }
        }
        self.push(&digits[16 - n..])
    }
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
    pub(crate) fn c(&self) -> *const libc::c_char {
        self.buf.as_ptr().cast()
    }
}

/// An owned fd, closed on drop.
pub(crate) struct Fd(pub(crate) i32);

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: we own the fd.
        unsafe { libc::close(self.0) };
    }
}

impl Fd {
    pub(crate) fn into_raw(self) -> i32 {
        let fd = self.0;
        core::mem::forget(self);
        fd
    }
}

pub(crate) fn fstat(fd: i32) -> Option<libc::stat> {
    // SAFETY: stat is plain data; fstat fills it.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live stat buffer; fstat(2) only writes into it.
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(st)
}

pub(crate) fn is_reg(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG
}

/// `pread` exactly `buf.len()` bytes.
pub(crate) fn pread_all(fd: i32, buf: &mut [u8], mut off: u64) -> bool {
    let mut done = 0;
    while done < buf.len() {
        // SAFETY: writes into buf[done..].
        let n = unsafe {
            libc::pread(
                fd,
                buf[done..].as_mut_ptr().cast(),
                buf.len() - done,
                off as libc::off_t,
            )
        };
        if n <= 0 {
            return false;
        }
        done += n as usize;
        off += n as u64;
    }
    true
}

pub(crate) fn pwrite_all(fd: i32, buf: &[u8], mut off: u64) -> bool {
    let mut done = 0;
    while done < buf.len() {
        // SAFETY: reads from buf[done..].
        let n = unsafe {
            libc::pwrite(
                fd,
                buf[done..].as_ptr().cast(),
                buf.len() - done,
                off as libc::off_t,
            )
        };
        if n <= 0 {
            return false;
        }
        done += n as usize;
        off += n as u64;
    }
    true
}

/// The layout fd for the image open as `src_fd`, whose `sections` are to be laid out, in
/// `cache_dir`: a valid existing layout, or a new one. `None` when the image is not worth a
/// layout or anything fails (the caller then reads the sections as before).
pub fn open_layout(src_fd: i32, cache_dir: &[u8], sections: &[Section]) -> Option<i32> {
    let st = fstat(src_fd)?;
    if !is_reg(&st) || !usable(sections, st.st_size as u64) {
        return None;
    }
    let src = Source {
        dev: st.st_dev as u64,
        ino: st.st_ino,
        size: st.st_size as u64,
        mtime: st.st_mtime,
        mtime_ns: st.st_mtime_nsec,
    };
    let meta = Meta::new(&src, sections);
    let len = sections.iter().map(|s| s.rva + s.size).max()?;
    let mut path = CPath::new(cache_dir)?;
    path.push(b"/")?;
    let key = [
        src.dev,
        src.ino,
        src.size,
        src.mtime as u64,
        src.mtime_ns as u64,
        fnv(meta.bytes()),
    ];
    for (i, v) in key.into_iter().enumerate() {
        if i > 0 {
            path.push(b"-")?;
        }
        path.hex(v)?;
    }
    path.push(b".img")?;
    if let Some(fd) = open_valid(&path, &meta, len) {
        return Some(fd.into_raw());
    }
    write_layout(src_fd, cache_dir, &path, &meta, sections, len)?;
    open_valid(&path, &meta, len).map(Fd::into_raw)
}

fn open_valid(path: &CPath, meta: &Meta, len: u64) -> Option<Fd> {
    // SAFETY: NUL-terminated path.
    let fd = unsafe {
        libc::open(
            path.c(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let fd = Fd(fd);
    let st = fstat(fd.0)?;
    if !is_reg(&st) || st.st_size as u64 != len {
        return None;
    }
    let mut got = [0u8; PAGE as usize];
    let got = &mut got[..meta.len];
    (pread_all(fd.0, got, 0) && got == meta.bytes()).then_some(fd)
}

pub(crate) static SEQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn write_layout(
    src_fd: i32,
    dir: &[u8],
    path: &CPath,
    meta: &Meta,
    sections: &[Section],
    len: u64,
) -> Option<()> {
    let d = CPath::new(dir)?;
    // SAFETY: NUL-terminated path; EEXIST is fine.
    if unsafe { libc::mkdir(d.c(), 0o700) } != 0 && errno() != libc::EEXIST {
        return None;
    }
    let mut tmp = CPath::new(&path.buf[..path.len])?;
    tmp.push(b".tmp.")?;
    // SAFETY: getpid has no preconditions.
    tmp.hex(unsafe { libc::getpid() } as u64)?;
    tmp.push(b".")?;
    tmp.hex(SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed) as u64)?;
    // SAFETY: NUL-terminated path.
    let out = unsafe {
        libc::open(
            tmp.c(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if out < 0 {
        return None;
    }
    let out = Fd(out);
    // The data reaches the disk before the name does: a crash between the two must not leave
    // a complete-looking layout with missing pages (the metadata check cannot see that).
    // SAFETY: fsync and rename get an open descriptor and NUL-terminated paths.
    let ok = fill(src_fd, out.0, meta, sections, len)
        && unsafe { libc::fsync(out.0) } == 0
        && unsafe { libc::rename(tmp.c(), path.c()) } == 0;
    if !ok {
        // SAFETY: NUL-terminated path.
        unsafe { libc::unlink(tmp.c()) };
    }
    ok.then_some(())
}

fn fill(src: i32, out: i32, meta: &Meta, sections: &[Section], len: u64) -> bool {
    // SAFETY: plain call on our fd.
    if unsafe { libc::ftruncate(out, len as libc::off_t) } != 0 {
        return false;
    }
    // SAFETY: anonymous mapping, unmapped below.
    let buf = unsafe {
        libc::mmap(
            ptr::null_mut(),
            COPY_BUF,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if buf == libc::MAP_FAILED {
        return false;
    }
    // SAFETY: COPY_BUF bytes, ours until munmap.
    let b = unsafe { core::slice::from_raw_parts_mut(buf.cast::<u8>(), COPY_BUF) };
    let mut ok = true;
    'all: for s in sections {
        let mut done = 0u64;
        while done < s.size {
            let n = (s.size - done).min(COPY_BUF as u64) as usize;
            if !pread_all(src, &mut b[..n], s.file_offset + done)
                || !pwrite_all(out, &b[..n], s.rva + done)
            {
                ok = false;
                break 'all;
            }
            done += n as u64;
        }
    }
    // SAFETY: our mapping.
    unsafe { libc::munmap(buf, COPY_BUF) };
    ok && pwrite_all(out, meta.bytes(), 0)
}

pub(crate) fn errno() -> i32 {
    crate::host::errno()
}

/// C entry: `sections` holds `count` triples (rva, file_offset, size). Returns a new
/// read-only fd of the layout, or -1.
///
/// # Safety
/// `cache_dir` is a NUL-terminated path; `sections` points to `3 * count` u64 values.
pub unsafe fn open_layout_fd(
    fd: i32,
    cache_dir: *const libc::c_char,
    sections: *const u64,
    count: u32,
) -> i32 {
    if fd < 0 || cache_dir.is_null() || sections.is_null() || count as usize > MAX_SECTIONS {
        return -1;
    }
    // SAFETY: per the contract above.
    let dir = unsafe { core::ffi::CStr::from_ptr(cache_dir) }.to_bytes();
    // SAFETY: checked non-null above; the caller's contract gives 3 * count readable u64 values (count <= MAX_SECTIONS).
    let raw = unsafe { core::slice::from_raw_parts(sections, 3 * count as usize) };
    let mut secs = [Section {
        rva: 0,
        file_offset: 0,
        size: 0,
    }; MAX_SECTIONS];
    for (d, c) in secs.iter_mut().zip(raw.as_chunks::<3>().0) {
        *d = Section {
            rva: c[0],
            file_offset: c[1],
            size: c[2],
        };
    }
    open_layout(fd, dir, &secs[..count as usize]).unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::path::{Path, PathBuf};

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-ntmem-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn source(dir: &Path, len: usize) -> (PathBuf, Vec<u8>) {
        let data: Vec<u8> = (0..len).map(|i| (i * 7 + i / 4096) as u8).collect();
        let p = dir.join("app.exe");
        File::create(&p).unwrap().write_all(&data).unwrap();
        (p, data)
    }

    fn layout(src: &File, cache: &Path, secs: &[Section]) -> Option<File> {
        open_layout(src.as_raw_fd(), cache.as_os_str().as_bytes(), secs)
            // SAFETY: a new fd we own.
            .map(|fd| unsafe { File::from_raw_fd(fd) })
    }

    fn sec(rva: u64, file_offset: u64, size: u64) -> Section {
        Section {
            rva,
            file_offset,
            size,
        }
    }

    #[test]
    fn layout_has_sections_at_their_rva_and_is_reused() {
        let d = tmpdir("reuse");
        let (p, data) = source(&d, 3 << 20);
        let secs = [
            sec(0x1000, 0x400, 0x200000),
            sec(0x202000, 0x200400, 0x80000),
        ];
        let cache = d.join("cache");
        let f = File::open(&p).unwrap();
        let l = layout(&f, &cache, &secs).expect("layout");
        for s in &secs {
            let mut got = vec![0u8; s.size as usize];
            l.read_exact_at(&mut got, s.rva).unwrap();
            assert_eq!(
                got,
                data[s.file_offset as usize..(s.file_offset + s.size) as usize]
            );
        }
        assert_eq!(l.metadata().unwrap().len(), 0x282000);
        let ino = l.metadata().unwrap().ino();
        // Second open: same file, nothing rewritten, no temporaries left.
        let l2 = layout(&f, &cache, &secs).unwrap();
        assert_eq!(l2.metadata().unwrap().ino(), ino);
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
        // A different section list is a different layout.
        let l3 = layout(&f, &cache, &[sec(0x1000, 0x600, 0x200000)]).unwrap();
        assert_ne!(l3.metadata().unwrap().ino(), ino);
        // The C entry point agrees.
        let dir = std::ffi::CString::new(cache.as_os_str().as_bytes()).unwrap();
        let raw: Vec<u64> = secs
            .iter()
            .flat_map(|s| [s.rva, s.file_offset, s.size])
            .collect();
        // SAFETY: valid arguments.
        let fd = unsafe { open_layout_fd(f.as_raw_fd(), dir.as_ptr(), raw.as_ptr(), 2) };
        // SAFETY: a new fd we own.
        let l4 = unsafe { File::from_raw_fd(fd) };
        assert_eq!(l4.metadata().unwrap().ino(), ino);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn modified_source_gets_a_new_layout() {
        let d = tmpdir("modified");
        let (p, _) = source(&d, 2 << 20);
        let secs = [sec(0x1000, 0x200, 0x100000)];
        let cache = d.join("cache");
        let old = layout(&File::open(&p).unwrap(), &cache, &secs)
            .unwrap()
            .metadata()
            .unwrap()
            .ino();
        // Rewrite in place with a different mtime.
        let f = OpenOptions::new().write(true).open(&p).unwrap();
        f.write_all_at(&[0xAA; 16], 0x200).unwrap();
        f.set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000),
        )
        .unwrap();
        drop(f);
        let l2 = layout(&File::open(&p).unwrap(), &cache, &secs).unwrap();
        assert_ne!(l2.metadata().unwrap().ino(), old);
        let mut got = [0u8; 16];
        l2.read_exact_at(&mut got, 0x1000).unwrap();
        assert_eq!(got, [0xAA; 16]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn corrupt_layout_is_replaced_and_symlinks_are_not_followed() {
        let d = tmpdir("corrupt");
        let (p, data) = source(&d, 2 << 20);
        let secs = [sec(0x1000, 0x200, 0x100000)];
        let cache = d.join("cache");
        let f = File::open(&p).unwrap();
        drop(layout(&f, &cache, &secs).unwrap());
        let entry = fs::read_dir(&cache)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        // Damage the metadata: the next open rebuilds it.
        OpenOptions::new()
            .write(true)
            .open(&entry)
            .unwrap()
            .write_all_at(b"XX", 0)
            .unwrap();
        let l = layout(&f, &cache, &secs).unwrap();
        let mut got = vec![0u8; 64];
        l.read_exact_at(&mut got, 0x1000).unwrap();
        assert_eq!(got, data[0x200..0x240]);
        // A symlink planted at the layout's name is not followed: rebuilt in its place.
        fs::remove_file(&entry).unwrap();
        let decoy = d.join("decoy");
        fs::write(&decoy, b"decoy").unwrap();
        std::os::unix::fs::symlink(&decoy, &entry).unwrap();
        let l = layout(&f, &cache, &secs).unwrap();
        l.read_exact_at(&mut got, 0x1000).unwrap();
        assert_eq!(got, data[0x200..0x240]);
        assert_eq!(fs::read(&decoy).unwrap(), b"decoy");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_what_it_cannot_lay_out() {
        let d = tmpdir("refuse");
        let (p, _) = source(&d, 2 << 20);
        let f = File::open(&p).unwrap();
        let cache = d.join("cache");
        let cases: [&[Section]; 6] = [
            &[sec(0x1000, 0x200, 0x1000)],                         // too small
            &[sec(0x1200, 0x200, 0x100000)],                       // rva not page aligned
            &[sec(0x1000, 0x100000, 0x200000)],                    // past the end of the source
            &[sec(0, 0, 0x100000)],                                // in the metadata page
            &[sec(0x1000, 0, 0x100000), sec(0x2000, 0, 0x100000)], // overlap
            &[sec(u64::MAX - 0xfff, 0, 0x100000)],                 // wraps
        ];
        for s in cases {
            assert!(layout(&f, &cache, s).is_none(), "{s:?}");
        }
        assert!(!cache.exists());
        // A cache dir path too long for the stack buffer is refused, not truncated.
        let long = d.join("x".repeat(PATH_MAX));
        assert!(layout(&f, &long, &[sec(0x1000, 0x200, 0x100000)]).is_none());
        fs::remove_dir_all(&d).unwrap();
    }
}
