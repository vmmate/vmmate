// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.3a: Wine's builtin DLLs mapped from the section the program already made
//! (docs/designs/k5-sections.md §4).
//!
//! When a process maps an image section whose file is a Wine builtin, ntdll looks for "the" builtin
//! of that name in the engine's library directories and maps that file instead (Wine's load order:
//! the engine's copy wins over the prefix's). Each candidate is a server open (a failed one for
//! every directory searched before the right one), and the found one a second open and a second
//! image section. The prefix's system32 copy is normally byte-identical to the engine's (wineboot
//! installs it from there), so the second section maps the same bytes.
//!
//! - A candidate path that `stat` says does not exist is answered "not found" in the process: Wine's
//!   open of it could only end in "not found" (its own fallback `stat`s the path the same way).
//! - When the candidate exists and its contents are byte-identical to the file of the section being
//!   mapped, ntdll maps that section. Identity is decided once per environment by comparing the
//!   contents, and remembered in `<prefix>/.vmmate-sections/same-builtins` keyed by both files'
//!   (device, inode, size, modification time), so a changed file is compared again.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A file's identity for the cache.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FileKey {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: u64,
}

impl FileKey {
    #[allow(
        clippy::unnecessary_cast,
        reason = "st_dev is an i32 on Darwin, a u64 on Linux"
    )]
    pub fn of(st: &libc::stat) -> FileKey {
        FileKey {
            dev: st.st_dev as u64,
            ino: st.st_ino,
            size: st.st_size as u64,
            mtime_ns: (st.st_mtime as u64)
                .wrapping_mul(1_000_000_000)
                .wrapping_add(st.st_mtime_nsec as u64),
        }
    }
}

pub const RECORD: usize = 72;
const MAGIC: u32 = u32::from_le_bytes(*b"MVSB");

/// A cache record: magic, result (1 same, 2 different), then both keys.
pub fn encode(a: &FileKey, b: &FileKey, same: bool) -> [u8; RECORD] {
    let mut r = [0u8; RECORD];
    r[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    r[4..8].copy_from_slice(&(if same { 1u32 } else { 2 }).to_le_bytes());
    for (i, v) in [
        a.dev, a.ino, a.size, a.mtime_ns, b.dev, b.ino, b.size, b.mtime_ns,
    ]
    .iter()
    .enumerate()
    {
        r[8 + i * 8..16 + i * 8].copy_from_slice(&v.to_le_bytes());
    }
    r
}

fn u64_at(r: &[u8], o: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&r[o..o + 8]);
    u64::from_le_bytes(b)
}

/// Looks `(a, b)` up in a records buffer (the last record for the pair wins). None: unknown.
pub fn lookup(buf: &[u8], a: &FileKey, b: &FileKey) -> Option<bool> {
    let mut found = None;
    for r in buf.as_chunks::<RECORD>().0 {
        if r[0..4] != MAGIC.to_le_bytes() {
            continue;
        }
        let k = |o: usize| FileKey {
            dev: u64_at(r, o),
            ino: u64_at(r, o + 8),
            size: u64_at(r, o + 16),
            mtime_ns: u64_at(r, o + 24),
        };
        if k(8) == *a && k(40) == *b {
            match r[4] {
                1 => found = Some(true),
                2 => found = Some(false),
                _ => {}
            }
        }
    }
    found
}

/// The process's view of the cache file (read once) plus what it learnt since.
const CAP: usize = 128 * 1024;
struct Cache {
    lock: AtomicBool,
    buf: core::cell::UnsafeCell<[u8; CAP]>,
    len: core::cell::UnsafeCell<usize>,
    loaded: core::cell::UnsafeCell<bool>,
}
// SAFETY: the cells are only touched with `lock` held.
unsafe impl Sync for Cache {}
static CACHE: Cache = Cache {
    lock: AtomicBool::new(false),
    buf: core::cell::UnsafeCell::new([0; CAP]),
    len: core::cell::UnsafeCell::new(0),
    loaded: core::cell::UnsafeCell::new(false),
};

/// Every signal blocked while held (a suspended holder stalls the others).
struct Held(
    #[allow(
        dead_code,
        reason = "held only for its Drop, which restores the signal mask"
    )]
    crate::sig::Blocked,
);
impl Held {
    fn take() -> Held {
        let signals = crate::sig::Blocked::new();
        while CACHE
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Held(signals)
    }
}
impl Drop for Held {
    fn drop(&mut self) {
        CACHE.lock.store(false, Ordering::Release);
    }
}

/// `<dir>/.vmmate-sections/same-builtins` as a NUL-terminated path (None: too long).
fn cache_path(dir: &[u8], out: &mut [u8; 1100]) -> Option<usize> {
    const SUB: &[u8] = b"/.vmmate-sections";
    const NAME: &[u8] = b"/same-builtins";
    let n = dir.len() + SUB.len() + NAME.len();
    if dir.is_empty() || n + 1 > out.len() {
        return None;
    }
    out[..dir.len()].copy_from_slice(dir);
    out[dir.len()..dir.len() + SUB.len()].copy_from_slice(SUB);
    out[dir.len() + SUB.len()..n].copy_from_slice(NAME);
    out[n] = 0;
    Some(dir.len() + SUB.len())
}

fn load(dir: &[u8], _h: &Held) {
    // SAFETY: the lock is held.
    let (buf, len, loaded) = unsafe {
        (
            &mut *CACHE.buf.get(),
            &mut *CACHE.len.get(),
            &mut *CACHE.loaded.get(),
        )
    };
    if *loaded {
        return;
    }
    *loaded = true;
    let mut path = [0u8; 1100];
    if cache_path(dir, &mut path).is_none() {
        return;
    }
    // SAFETY: NUL-terminated path, reads into our buffer.
    unsafe {
        let fd = libc::open(path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return;
        }
        let mut n = 0usize;
        while n < CAP {
            let r = libc::read(fd, buf.as_mut_ptr().add(n).cast(), CAP - n);
            if r <= 0 {
                break;
            }
            n += r as usize;
        }
        libc::close(fd);
        *len = n - n % RECORD;
    }
}

fn remember(dir: &[u8], rec: &[u8; RECORD], _h: &Held) {
    // SAFETY: the lock is held.
    let (buf, len) = unsafe { (&mut *CACHE.buf.get(), &mut *CACHE.len.get()) };
    if *len + RECORD <= CAP {
        buf[*len..*len + RECORD].copy_from_slice(rec);
        *len += RECORD;
    }
    let mut path = [0u8; 1100];
    let Some(dlen) = cache_path(dir, &mut path) else {
        return;
    };
    // SAFETY: NUL-terminated paths; one O_APPEND write of a whole record (atomic for a regular
    // file), so concurrent processes never interleave records.
    unsafe {
        path[dlen] = 0;
        libc::mkdir(path.as_ptr().cast(), 0o700);
        path[dlen] = b'/';
        let fd = libc::open(
            path.as_ptr().cast(),
            libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_CLOEXEC,
            0o600,
        );
        if fd >= 0 {
            libc::write(fd, rec.as_ptr().cast(), RECORD);
            libc::close(fd);
        }
    }
}

/// Compares the contents of two open files of equal size.
fn same_contents(fa: i32, fb: i32, size: u64) -> bool {
    if size == 0 {
        return true;
    }
    let len = size as usize;
    // SAFETY: read-only private mappings of whole files, unmapped before returning.
    unsafe {
        let pa = libc::mmap(
            core::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fa,
            0,
        );
        if pa == libc::MAP_FAILED {
            return false;
        }
        let pb = libc::mmap(
            core::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fb,
            0,
        );
        if pb == libc::MAP_FAILED {
            libc::munmap(pa, len);
            return false;
        }
        let same = core::slice::from_raw_parts(pa as *const u8, len)
            == core::slice::from_raw_parts(pb as *const u8, len);
        libc::munmap(pa, len);
        libc::munmap(pb, len);
        same
    }
}

fn cstr<'a>(p: *const libc::c_char) -> &'a [u8] {
    if p.is_null() {
        return b"";
    }
    // SAFETY: callers pass NUL-terminated strings.
    unsafe { core::ffi::CStr::from_ptr(p).to_bytes() }
}

// ---------------------------------------------------------------- FFI (ntdll unix/loader.c)

/// 1 when `path` does not exist for `stat` (a builtin candidate Wine's open could only find
/// missing), else 0.
///
/// # Safety
/// `path` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_builtin_missing(path: *const libc::c_char) -> i32 {
    if super::vmm_sec_features() & super::SEC_BUILTIN_SAME == 0 || path.is_null() {
        return 0;
    }
    // SAFETY: zeroed stat buffer, caller's path.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `path` is non-null (checked above) and NUL-terminated per this fn's contract; `st` is
    // a live local stat buffer.
    let missing = unsafe { libc::stat(path, &mut st) } != 0;
    if missing {
        super::bump(super::ctr::BUILTIN_MISSING);
    }
    missing as i32
}

/// Engine files this process mapped through Wine's own builtin path (the unix loader maps ntdll,
/// the WoW64 DLLs and a few more that way, before load_builtin is involved). A later mapping of the
/// same builtin must stay on that file: the server shares one descriptor, and with it one map
/// address, between the mappings of a file, so Wine re-maps such an image elsewhere
/// (`STATUS_IMAGE_NOT_AT_BASE`), where the prefix's copy would get an address of its own.
static LOADED: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];

#[allow(
    clippy::unnecessary_cast,
    reason = "st_dev is an i32 on Darwin, a u64 on Linux"
)]
fn inode_key(st: &libc::stat) -> u64 {
    // device and inode folded into one non-zero word (a collision only costs the shortcut)
    ((st.st_dev as u64) << 40 ^ st.st_ino).max(1)
}

fn loaded(key: u64) -> bool {
    LOADED.iter().any(|k| k.load(Ordering::Relaxed) == key)
}

/// Notes that the engine file at `path` was opened and mapped through Wine's own builtin path.
///
/// # Safety
/// `path` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_builtin_loaded(path: *const libc::c_char) {
    if path.is_null() {
        return;
    }
    // SAFETY: zeroed stat buffer, caller's path.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `path` is non-null (checked above) and NUL-terminated per this fn's contract; `st` is
    // a live local stat buffer.
    if unsafe { libc::stat(path, &mut st) } != 0 {
        return;
    }
    let key = inode_key(&st);
    if loaded(key) {
        return;
    }
    for k in &LOADED {
        if k.compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

/// 1 when the file at `path` has exactly the contents of the open file `fd` (the file of the image
/// section being mapped), remembered under `dir` (the prefix); 0 otherwise or when unsure (also
/// when `path` is an engine file this process already mapped through Wine's path).
///
/// # Safety
/// `path` and `dir` are NUL-terminated (dir may be NULL: no cache file).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_same_file(
    fd: i32,
    path: *const libc::c_char,
    dir: *const libc::c_char,
) -> i32 {
    if super::vmm_sec_features() & super::SEC_BUILTIN_SAME == 0 || fd < 0 || path.is_null() {
        return 0;
    }
    // SAFETY: zeroed stat buffers; fstat of the caller's descriptor.
    let (mut sa, mut sb): (libc::stat, libc::stat) =
        unsafe { (core::mem::zeroed(), core::mem::zeroed()) };
    // SAFETY: `sa` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut sa) } != 0 || sa.st_mode & libc::S_IFMT != libc::S_IFREG {
        return 0;
    }
    // SAFETY: caller's path.
    let fb = unsafe { libc::open(path, libc::O_RDONLY | libc::O_CLOEXEC) };
    if fb < 0 {
        return 0;
    }
    // SAFETY: our descriptor.
    if unsafe { libc::fstat(fb, &mut sb) } != 0 || sb.st_mode & libc::S_IFMT != libc::S_IFREG {
        // SAFETY: `fb` is the descriptor opened just above and not used again.
        unsafe { libc::close(fb) };
        return 0;
    }
    let (ka, kb) = (FileKey::of(&sa), FileKey::of(&sb));
    if (ka.dev != kb.dev || ka.ino != kb.ino) && loaded(inode_key(&sb)) {
        // SAFETY: our descriptor.
        unsafe { libc::close(fb) };
        super::bump(super::ctr::BUILTIN_OTHER);
        return 0;
    }
    let dir = cstr(dir);
    let same = if ka.dev == kb.dev && ka.ino == kb.ino {
        true
    } else if ka.size != kb.size {
        false
    } else {
        let known = {
            let h = Held::take();
            load(dir, &h);
            // SAFETY: the lock is held.
            let (buf, len) = unsafe { (&*CACHE.buf.get(), *CACHE.len.get()) };
            lookup(&buf[..len], &ka, &kb)
        };
        match known {
            Some(s) => s,
            None => {
                let s = same_contents(fd, fb, ka.size);
                let h = Held::take();
                remember(dir, &encode(&ka, &kb, s), &h);
                super::bump(super::ctr::BUILTIN_COMPARED);
                s
            }
        }
    };
    // SAFETY: our descriptor.
    unsafe { libc::close(fb) };
    super::bump(if same {
        super::ctr::BUILTIN_SAME
    } else {
        super::ctr::BUILTIN_OTHER
    });
    same as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    #[test]
    fn records_round_trip_and_last_wins() {
        let a = FileKey {
            dev: 1,
            ino: 2,
            size: 3,
            mtime_ns: 4,
        };
        let b = FileKey {
            dev: 1,
            ino: 9,
            size: 3,
            mtime_ns: 5,
        };
        let c = FileKey {
            dev: 1,
            ino: 9,
            size: 3,
            mtime_ns: 6,
        };
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode(&a, &b, true));
        assert_eq!(lookup(&buf, &a, &b), Some(true));
        assert_eq!(lookup(&buf, &b, &a), None, "ordered pair");
        assert_eq!(lookup(&buf, &a, &c), None, "the file changed");
        buf.extend_from_slice(&encode(&a, &b, false));
        assert_eq!(lookup(&buf, &a, &b), Some(false));
        let mut junk = encode(&a, &c, true);
        junk[0] ^= 1;
        buf.extend_from_slice(&junk);
        assert_eq!(lookup(&buf, &a, &c), None, "bad magic ignored");
    }

    #[test]
    fn compares_contents() {
        let dir = std::env::temp_dir().join(std::format!("vmm-same-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (p1, p2, p3) = (dir.join("a"), dir.join("b"), dir.join("c"));
        std::fs::write(&p1, std::vec![7u8; 100_000]).unwrap();
        std::fs::write(&p2, std::vec![7u8; 100_000]).unwrap();
        let mut d = std::vec![7u8; 100_000];
        d[99_999] = 8;
        std::fs::write(&p3, d).unwrap();
        use std::os::fd::AsRawFd;
        let (f1, f2, f3) = (
            std::fs::File::open(&p1).unwrap(),
            std::fs::File::open(&p2).unwrap(),
            std::fs::File::open(&p3).unwrap(),
        );
        assert!(same_contents(f1.as_raw_fd(), f2.as_raw_fd(), 100_000));
        assert!(!same_contents(f1.as_raw_fd(), f3.as_raw_fd(), 100_000));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
