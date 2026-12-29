//! The translated-shader cache on disk: one authenticated file per shader.
//!
//! **Where.** `<root>/<build>/<name>`, `root` = `$WINEPREFIX/.vmmate-xlate` (inside the environment,
//! so its own write grant covers it), `build` = hex of the executor binary's identity
//! (`build_id`), `name` = hex of [`entry_key`]. Every file is opened relative to a directory opened
//! without following links, itself opened without following links, so a link planted by the guest is
//! never followed; files are written whole to a private temporary and renamed into place, so a
//! reader sees a whole file or none (several processes of one environment share the directory).
//!
//! **Trust.** The guest can write the environment, so a planted file could choose MSL and reflection
//! the executor then uses. Every file therefore carries an HMAC-SHA256 tag over all its bytes under a
//! key derived from the environment's secret (`VMMATE_X86_TC_KEY`, made per environment by the
//! controller, kept in the data home; x86-emulator.md 10.16): [`derive_secret`]. A file another
//! environment wrote (a clone, a base, a shared root) does not verify and is a miss. No secret, no
//! cache. A guest that reads its own process environment could forge files for its own environment
//! only; their MSL then runs in its own process's GPU context, and the record is range-checked on
//! decode ([`crate::ShaderRecord::validate`]) like a fresh translation.
//!
//! **Format 1.** `"MVXC"`, version u32 LE, key [32], payload length u32 LE, payload, tag [32] =
//! HMAC-SHA256(secret, every byte before it). The file repeats its key, so a renamed file is refused.
//!
//! **Pack (5.10, `VMMATE_XLATE_PACK=1`).** [`DiskCache::enable_pack`] keeps the build's entries in
//! one file, `<build>/pack`: the same sealed records appended one after another, found through
//! an index this process builds by walking their headers, appended under the file's flock. A
//! record that fails any check is a miss and is translated again; the walk stops at the first
//! header that is not a whole record, and the next append cuts that tail.

use crate::counters::Counters;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

pub type Key = [u8; 32];

pub const MAGIC: [u8; 4] = *b"MVXC";
pub const VERSION: u32 = 1;
/// Largest payload stored or read (an MSL source and its reflection; bigger ones are not cached).
pub const MAX_PAYLOAD: usize = 8 << 20;
const HEADER: usize = 4 + 4 + 32 + 4;
const TAG: usize = 32;
/// The key derivation's label (domain separation from the x86 code cache's own use of the secret).
const LABEL: &[u8] = b"vmmate-xlate cache v1";
/// Directory entries a sweep looks at, at most.
const MAX_SWEEP: usize = 100_000;
/// Other builds' directories are swept only when unchanged this long (a sibling process of another
/// engine build may still be using one).
const SWEEP_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Temporaries in the current build's directory older than this were left by a crash or an exit
/// mid-write (a write takes milliseconds).
const TMP_AGE: std::time::Duration = std::time::Duration::from_secs(3600);
/// Payload bytes [`DiskCache::put_async`] holds for its writer at most: a put past it is dropped and
/// counted (`cache_write_drops`), so a burst of translations never grows memory without bound.
const QUEUE_BYTES: usize = 32 << 20;

/// Puts waiting for a cache's writer thread ([`DiskCache::put_async`]).
#[derive(Default)]
struct Writer {
    q: std::sync::Mutex<Queue>,
    ready: std::sync::Condvar,
    started: std::sync::OnceLock<()>,
    /// The writer thread could not be spawned: puts run on the caller as before.
    inline: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Queue {
    items: std::collections::VecDeque<(Key, Vec<u8>)>,
    bytes: usize,
}

/// Bytes a pack holds before an append starts a new one (5.10): well above a title's working set
/// (FFXIV's ~16k entries come to ~256 MiB), since a new pack drops every entry.
const PACK_CAP: u64 = 1 << 30;
/// Records a pack's index holds at most: a planted pack of tiny records never grows memory past it.
const PACK_RECORDS: usize = 200_000;
/// Payload bytes the writer thread appends to a pack in one write at most.
const PACK_BATCH: usize = 4 << 20;
/// The pack's name in the build directory (a cache file's name is 64 hex digits).
const PACK: &str = "pack";

/// The build's pack file ([`DiskCache::enable_pack`], docs/designs/shader-xlate.md 5.10).
struct Pack {
    cap: u64,
    /// This process's one appender; across processes appends serialise on the file's flock.
    append: std::sync::Mutex<()>,
    st: std::sync::RwLock<PackState>,
}

struct PackState {
    file: std::sync::Arc<std::fs::File>,
    /// The end of the records this process has walked (the valid prefix).
    end: u64,
    /// Each key's newest record: its offset and payload length.
    index: std::collections::HashMap<Key, (u64, usize)>,
}

/// What a walk over a pack's headers found.
struct Walked {
    /// Each record's key, offset and payload length, in file order.
    found: Vec<(Key, u64, usize)>,
    /// Where the walk stopped.
    end: u64,
    /// It stopped at the cap or the record limit (the pack is full), not at the end of the file,
    /// a torn record or bytes that are not a record.
    full: bool,
}

/// Walks a pack's record headers from `from` while each record lies wholly inside `size` bytes
/// (`have`: records already indexed, counted against the limit). Lengths are bounded before use;
/// tags are not checked here, a get verifies the record it reads.
fn walk(f: &std::fs::File, from: u64, size: u64, cap: u64, have: usize) -> Walked {
    use std::os::unix::fs::FileExt;
    let mut found = Vec::new();
    let mut off = from;
    let mut h = [0u8; HEADER];
    while off < size {
        if off >= cap || have + found.len() >= PACK_RECORDS {
            return Walked {
                found,
                end: off,
                full: true,
            };
        }
        if size - off < (HEADER + TAG) as u64 || f.read_exact_at(&mut h, off).is_err() {
            break;
        }
        if h[..4] != MAGIC || h[4..8] != VERSION.to_le_bytes() {
            break;
        }
        let len = u32::from_le_bytes([h[40], h[41], h[42], h[43]]) as usize;
        let rec = (HEADER + len + TAG) as u64;
        if len > MAX_PAYLOAD || rec > size - off {
            break;
        }
        let mut k = [0u8; 32];
        k.copy_from_slice(&h[8..40]);
        found.push((k, off, len));
        off += rec;
    }
    Walked {
        found,
        end: off,
        full: false,
    }
}

/// An exclusive flock on a pack, released on drop.
struct Flock(std::sync::Arc<std::fs::File>);

impl Flock {
    fn take(f: std::sync::Arc<std::fs::File>) -> std::io::Result<Flock> {
        loop {
            // SAFETY: a descriptor the Arc keeps open.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Flock(f));
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

impl Drop for Flock {
    fn drop(&mut self) {
        // SAFETY: a descriptor the Arc keeps open.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Why a file was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Short,
    Magic,
    Version,
    Key,
    Length,
    Tag,
}

/// The file name key of a shader: sha256 over a domain label, the executor build, the translation
/// options (everything outside the bytecode that changes a translation) and the bytecode.
pub fn entry_key(build: &[u8], options: &[u8], bytecode: &[u8]) -> Key {
    let mut h = Sha256::new();
    h.update(b"vmmate-xlate entry v1\0");
    for part in [build, options] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.update(bytecode);
    h.finalize().into()
}

/// The cache key from the environment's secret (64 hex digits, as `VMMATE_X86_TC_KEY` carries it):
/// HMAC-SHA256(secret, label). None for anything but 64 hex digits.
pub fn derive_secret(hex: &str) -> Option<[u8; 32]> {
    let h = hex.as_bytes();
    if h.len() != 64 {
        return None;
    }
    let mut raw = [0u8; 32];
    for (i, b) in raw.iter_mut().enumerate() {
        let d = |c: u8| (c as char).to_digit(16);
        *b = (d(h[2 * i])? * 16 + d(h[2 * i + 1])?) as u8;
    }
    let mut m = Hmac::<Sha256>::new_from_slice(&raw).ok()?;
    m.update(LABEL);
    Some(m.finalize().into_bytes().into())
}

fn tag(secret: &[u8; 32], bytes: &[u8]) -> Hmac<Sha256> {
    // HMAC accepts any key length
    let mut m = match Hmac::<Sha256>::new_from_slice(secret) {
        Ok(m) => m,
        Err(_) => unreachable!("HMAC takes keys of any length"),
    };
    m.update(bytes);
    m
}

/// A file holding `payload` under `key`.
pub fn seal(secret: &[u8; 32], key: &Key, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(HEADER + payload.len() + TAG);
    f.extend_from_slice(&MAGIC);
    f.extend_from_slice(&VERSION.to_le_bytes());
    f.extend_from_slice(key);
    f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    f.extend_from_slice(payload);
    let t = tag(secret, &f).finalize().into_bytes();
    f.extend_from_slice(&t);
    f
}

/// The payload of a file [`seal`] made under this secret and key, or why not. Bounded and
/// panic-free on any input (the fuzz target).
pub fn unseal<'a>(secret: &[u8; 32], key: &Key, file: &'a [u8]) -> Result<&'a [u8], Refusal> {
    if file.len() < HEADER + TAG {
        return Err(Refusal::Short);
    }
    let (body, t) = file.split_at(file.len() - TAG);
    if body[..4] != MAGIC {
        return Err(Refusal::Magic);
    }
    if body[4..8] != VERSION.to_le_bytes() {
        return Err(Refusal::Version);
    }
    if body[8..40] != key[..] {
        return Err(Refusal::Key);
    }
    let len = u32::from_le_bytes([body[40], body[41], body[42], body[43]]) as usize;
    if len > MAX_PAYLOAD || len != body.len() - HEADER {
        return Err(Refusal::Length);
    }
    // constant-time compare
    tag(secret, body)
        .verify_slice(t)
        .map_err(|_| Refusal::Tag)?;
    Ok(&body[HEADER..])
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn cstr(name: &str) -> std::io::Result<CString> {
    CString::new(name).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

/// Opens `name` under `dir` (or the path `name` when `dir` is None) as a directory, never
/// following a link; makes it (0700) first when `create`.
fn open_dir(dir: Option<&OwnedFd>, name: &CString, create: bool) -> std::io::Result<OwnedFd> {
    let at = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    if create {
        // SAFETY: a NUL-terminated name and a directory descriptor we own (or AT_FDCWD).
        let r = unsafe { libc::mkdirat(at, name.as_ptr(), 0o700) };
        if r != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
    }
    // SAFETY: as above; the descriptor returned is owned below.
    let fd = unsafe {
        libc::openat(
            at,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a descriptor we just opened.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Names a sweep may delete: cache files and temporaries.
fn ours(name: &str) -> bool {
    (name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        || (name.starts_with(".tmp-") && name.len() <= 128)
        || name == PACK
}

/// A file name (or a build directory name): hex digits only, 8 to 64 of them.
fn build_name(name: &str) -> bool {
    (8..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_hexdigit())
}

pub struct DiskCache {
    root_path: std::path::PathBuf,
    root: OwnedFd,
    dir: OwnedFd,
    build: String,
    secret: [u8; 32],
    counters: &'static Counters,
    writer: Writer,
    pack: Option<Pack>,
}

impl DiskCache {
    /// Opens (making them) `root` and its `build` directory (hex digits of the executor build).
    pub fn open(
        root: &Path,
        build: &[u8],
        secret: [u8; 32],
        counters: &'static Counters,
    ) -> std::io::Result<DiskCache> {
        if !root.is_absolute() || build.is_empty() || build.len() > 32 {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let r = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let root_path = root.to_path_buf();
        let root = open_dir(None, &r, true)?;
        let build = hex(build);
        let dir = open_dir(Some(&root), &cstr(&build)?, true)?;
        Ok(DiskCache {
            root_path,
            root,
            dir,
            build,
            secret,
            counters,
            writer: Writer::default(),
            pack: None,
        })
    }

    /// The decoded entry for `key`: `decode` turns a verified payload into the value (None: refused,
    /// counted as bad). Counts a hit, a miss or a bad file.
    pub fn get<R>(&self, key: &Key, decode: impl FnOnce(&[u8]) -> Option<R>) -> Option<R> {
        let c = self.counters;
        let bytes = match self.lookup(key) {
            Ok(Some(b)) => b,
            Ok(None) => {
                c.cache_misses.fetch_add(1, Relaxed);
                return None;
            }
            Err(()) => {
                c.cache_bad.fetch_add(1, Relaxed);
                return None;
            }
        };
        let r = unseal(&self.secret, key, &bytes).ok().and_then(decode);
        if r.is_some() {
            c.cache_hits.fetch_add(1, Relaxed);
        } else {
            c.cache_bad.fetch_add(1, Relaxed);
        }
        r
    }

    /// The record's bytes from the pack when its index holds the key, else from the entry's file.
    fn lookup(&self, key: &Key) -> Result<Option<Vec<u8>>, ()> {
        use std::os::unix::fs::FileExt;
        if let Some(p) = &self.pack {
            let hit = {
                let st = p.st.read().unwrap_or_else(|e| e.into_inner());
                st.index
                    .get(key)
                    .map(|&(off, len)| (st.file.clone(), off, len))
            };
            if let Some((f, off, len)) = hit {
                let mut b = vec![0; HEADER + len + TAG];
                return f
                    .read_exact_at(&mut b, off)
                    .map(|()| Some(b))
                    .map_err(|_| ());
            }
        }
        self.read(key)
    }

    /// The file's bytes; None when there is none, Err when it is not a regular file of a sane size.
    fn read(&self, key: &Key) -> Result<Option<Vec<u8>>, ()> {
        use std::io::Read;
        let name = cstr(&hex(key)).map_err(|_| ())?;
        // SAFETY: a NUL-terminated name under a directory descriptor we own.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return match e.kind() {
                std::io::ErrorKind::NotFound => Ok(None),
                _ => Err(()),
            };
        }
        // SAFETY: a descriptor we just opened, owned by the File.
        let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
        let m = f.metadata().map_err(|_| ())?;
        let max = (HEADER + MAX_PAYLOAD + TAG) as u64;
        if !m.file_type().is_file() || m.len() > max {
            return Err(());
        }
        let mut b = Vec::with_capacity(m.len() as usize);
        f.by_ref()
            .take(max + 1)
            .read_to_end(&mut b)
            .map_err(|_| ())?;
        Ok(Some(b))
    }

    /// Stores `payload` under `key` (whole or not at all): in the pack when it is on, else in the
    /// entry's own file. False: not stored.
    pub fn put(&self, key: &Key, payload: &[u8]) -> bool {
        if payload.len() > MAX_PAYLOAD {
            return false;
        }
        let ok = match &self.pack {
            Some(p) => self.pack_append(p, &[(key, payload)]).is_ok(),
            None => self.put_file(key, payload).is_ok(),
        };
        self.count_writes(ok, 1);
        ok
    }

    fn count_writes(&self, ok: bool, n: u64) {
        let c = if ok {
            &self.counters.cache_writes
        } else {
            &self.counters.cache_write_errors
        };
        c.fetch_add(n, Relaxed);
    }

    /// The entry's own file: written whole to a private temporary, then renamed into place.
    fn put_file(&self, key: &Key, payload: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = hex(key);
        let tmp = format!(
            ".tmp-{}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Relaxed),
            &name[..16]
        );
        let (t, n) = (cstr(&tmp)?, cstr(&name)?);
        let d = self.dir.as_raw_fd();
        // SAFETY: NUL-terminated names under a directory descriptor we own.
        let fd = unsafe {
            libc::openat(
                d,
                t.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a descriptor we just opened, owned by the File.
        let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
        let written = f.write_all(&seal(&self.secret, key, payload));
        drop(f);
        let r = written.and_then(|()| {
            // SAFETY: as above.
            if unsafe { libc::renameat(d, t.as_ptr(), d, n.as_ptr()) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
        if r.is_err() {
            // SAFETY: as above.
            unsafe { libc::unlinkat(d, t.as_ptr(), 0) };
        }
        r
    }

    /// Keeps this build's entries in one pack file instead of a file each (`VMMATE_XLATE_PACK=1`,
    /// docs/designs/shader-xlate.md 5.10): opens (making it) `<build>/pack` and indexes its
    /// records. Entries already in files still hit. Err: no pack (a link, a directory or anything
    /// but a regular file in its place); the cache keeps a file per entry.
    pub fn enable_pack(&mut self) -> std::io::Result<()> {
        self.enable_pack_capped(PACK_CAP)
    }

    fn enable_pack_capped(&mut self, cap: u64) -> std::io::Result<()> {
        let st = self.pack_state(cap)?;
        self.pack = Some(Pack {
            cap,
            append: Default::default(),
            st: std::sync::RwLock::new(st),
        });
        Ok(())
    }

    /// Opens (making it) the file the name `pack` names, never following a link, and indexes it.
    fn pack_state(&self, cap: u64) -> std::io::Result<PackState> {
        use std::os::unix::fs::MetadataExt;
        let n = cstr(PACK)?;
        // SAFETY: a NUL-terminated name under a directory descriptor we own.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                n.as_ptr(),
                libc::O_RDWR
                    | libc::O_CREAT
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC
                    | libc::O_NONBLOCK,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a descriptor we just opened, owned by the File.
        let f = unsafe { std::fs::File::from_raw_fd(fd) };
        let m = f.metadata()?;
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        // a hard link to a file elsewhere would have its tail cut by the first append
        if !m.file_type().is_file() || m.nlink() != 1 || m.uid() != me {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let w = walk(&f, 0, m.len(), cap, 0);
        Ok(PackState {
            file: std::sync::Arc::new(f),
            end: w.end,
            index: w.found.into_iter().map(|(k, o, l)| (k, (o, l))).collect(),
        })
    }

    /// Whether the name `pack` still names `f` (another process may have started a new pack).
    fn names_pack(&self, f: &std::fs::File) -> std::io::Result<bool> {
        let n = cstr(PACK)?;
        // SAFETY: all-zero stats are valid out-parameters.
        let (mut a, mut b): (libc::stat, libc::stat) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        // SAFETY: a descriptor the caller keeps open.
        if unsafe { libc::fstat(f.as_raw_fd(), &mut a) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a NUL-terminated name under a directory descriptor we own, never following a link.
        if unsafe {
            libc::fstatat(
                self.dir.as_raw_fd(),
                n.as_ptr(),
                &mut b,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let e = std::io::Error::last_os_error();
            return match e.kind() {
                std::io::ErrorKind::NotFound => Ok(false),
                _ => Err(e),
            };
        }
        Ok(a.st_dev == b.st_dev && a.st_ino == b.st_ino)
    }

    /// The flock on the pack the name `pack` names, first switching to that pack (and indexing it)
    /// when another process started a new one.
    fn lock_pack(&self, p: &Pack) -> std::io::Result<Flock> {
        for _ in 0..4 {
            let f = p.st.read().unwrap_or_else(|e| e.into_inner()).file.clone();
            let lock = Flock::take(f)?;
            if self.names_pack(&lock.0)? {
                return Ok(lock);
            }
            drop(lock);
            let fresh = self.pack_state(p.cap)?;
            *p.st.write().unwrap_or_else(|e| e.into_inner()) = fresh;
        }
        Err(std::io::ErrorKind::WouldBlock.into())
    }

    /// Appends sealed records for `items` to the pack in one write, under its flock. First walks
    /// what other processes appended since this one last looked, then starts a new pack when this
    /// one is full or the records would cross the cap, else cuts a torn tail (a crash mid-append;
    /// nobody else writes while the lock is held). A failed write is cut back off.
    fn pack_append(&self, p: &Pack, items: &[(&Key, &[u8])]) -> std::io::Result<()> {
        use std::os::unix::fs::FileExt;
        let bytes: u64 = items
            .iter()
            .map(|(_, v)| (HEADER + v.len() + TAG) as u64)
            .sum();
        if bytes > p.cap {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let _one = p.append.lock().unwrap_or_else(|e| e.into_inner());
        let mut rotated = false;
        loop {
            let lock = self.lock_pack(p)?;
            let f = &*lock.0;
            let size = f.metadata()?.len();
            let (from, have) = {
                let st = p.st.read().unwrap_or_else(|e| e.into_inner());
                if size < st.end {
                    (0, 0)
                } else {
                    (st.end, st.index.len())
                }
            };
            let w = walk(f, from, size, p.cap, have);
            let indexed = {
                let mut st = p.st.write().unwrap_or_else(|e| e.into_inner());
                if from == 0 {
                    st.index.clear();
                }
                st.index
                    .extend(w.found.into_iter().map(|(k, o, l)| (k, (o, l))));
                st.end = w.end;
                st.index.len()
            };
            if w.full || w.end + bytes > p.cap || indexed + items.len() > PACK_RECORDS {
                if rotated {
                    return Err(std::io::ErrorKind::StorageFull.into());
                }
                rotated = true;
                let n = cstr(PACK)?;
                // SAFETY: a NUL-terminated name under a directory descriptor we own; the name
                // names the pack we hold locked (lock_pack), so no process appends to it now.
                if unsafe { libc::unlinkat(self.dir.as_raw_fd(), n.as_ptr(), 0) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                continue;
            }
            if w.end < size {
                f.set_len(w.end)?;
            }
            let mut buf = Vec::with_capacity(bytes as usize);
            let mut at = Vec::with_capacity(items.len());
            for (k, v) in items {
                at.push((**k, (w.end + buf.len() as u64, v.len())));
                buf.extend_from_slice(&seal(&self.secret, k, v));
            }
            if let Err(e) = f.write_all_at(&buf, w.end) {
                let _ = f.set_len(w.end);
                return Err(e);
            }
            let mut st = p.st.write().unwrap_or_else(|e| e.into_inner());
            st.index.extend(at);
            st.end = w.end + bytes;
            return Ok(());
        }
    }

    /// [`DiskCache::put`] on this cache's writer thread at utility QoS, started by the first call: the
    /// caller (a translation worker, the executor) only queues the payload and never waits on the
    /// file system, where each put is a create, a write and a rename (a round trip each on a USB
    /// disk). False: not queued (over [`MAX_PAYLOAD`], or the queue already holds [`QUEUE_BYTES`]:
    /// dropped and counted). A put still queued when the process exits is lost; the next launch
    /// translates that shader again.
    pub fn put_async(&'static self, key: Key, payload: Vec<u8>) -> bool {
        if payload.len() > MAX_PAYLOAD {
            return false;
        }
        let w = &self.writer;
        w.started.get_or_init(|| {
            let spawned = std::thread::Builder::new()
                .name("vmmate-xlate-put".into())
                .spawn(move || self.write_queued());
            if spawned.is_err() {
                w.inline.store(true, Relaxed);
            }
        });
        if w.inline.load(Relaxed) {
            return self.put(&key, &payload);
        }
        {
            let mut q = w.q.lock().unwrap_or_else(|e| e.into_inner());
            if q.bytes + payload.len() > QUEUE_BYTES {
                drop(q);
                self.counters.cache_write_drops.fetch_add(1, Relaxed);
                return false;
            }
            q.bytes += payload.len();
            q.items.push_back((key, payload));
        }
        w.ready.notify_one();
        true
    }

    /// The writer thread: the queued puts in order for the life of the process, appended to the
    /// pack up to [`PACK_BATCH`] bytes in one write when it is on.
    fn write_queued(&self) {
        crate::qos::set_utility();
        let w = &self.writer;
        let most = if self.pack.is_some() { PACK_BATCH } else { 0 };
        loop {
            let batch = {
                let mut q = w.q.lock().unwrap_or_else(|e| e.into_inner());
                while q.items.is_empty() {
                    q = w.ready.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                let mut batch: Vec<(Key, Vec<u8>)> = Vec::new();
                let mut bytes = 0;
                while q
                    .items
                    .front()
                    .is_some_and(|i| batch.is_empty() || bytes + i.1.len() <= most)
                {
                    let Some(item) = q.items.pop_front() else {
                        break;
                    };
                    q.bytes -= item.1.len();
                    bytes += item.1.len();
                    batch.push(item);
                }
                batch
            };
            match &self.pack {
                Some(p) => {
                    let items: Vec<(&Key, &[u8])> =
                        batch.iter().map(|(k, v)| (k, v.as_slice())).collect();
                    let ok = self.pack_append(p, &items).is_ok();
                    self.count_writes(ok, batch.len() as u64);
                }
                None => {
                    for (k, v) in &batch {
                        self.put(k, v);
                    }
                }
            }
        }
    }

    /// Removes the directories of other builds untouched for a day (their cache files and
    /// temporaries; a link is removed as itself, never followed; names are listed by path, every
    /// removal goes through descriptors). Returns the files removed.
    pub fn sweep_other_builds(&self) -> usize {
        self.sweep(SWEEP_AGE)
    }

    /// [`DiskCache::sweep_other_builds`] on a thread of its own at utility QoS.
    pub fn sweep_in_background(&'static self) {
        let _ = std::thread::Builder::new()
            .name("vmmate-xlate-sweep".into())
            .spawn(move || {
                crate::qos::set_utility();
                self.sweep_other_builds();
            });
    }

    /// Removes this build's own temporaries older than `age` (crash or exit mid-write).
    fn sweep_temporaries(&self, age: std::time::Duration) -> usize {
        let Ok(rd) = std::fs::read_dir(self.root_path.join(&self.build)) else {
            return 0;
        };
        let now = std::time::SystemTime::now();
        let mut removed = 0;
        for e in rd.take(MAX_SWEEP).flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.starts_with(".tmp-") || name.len() > 128 {
                continue;
            }
            let Ok(c) = cstr(&name) else { continue };
            // SAFETY: an all-zero stat is a valid out-parameter; a NUL-terminated name under a
            // directory descriptor we own, never following a link.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: as above.
            if unsafe {
                libc::fstatat(
                    self.dir.as_raw_fd(),
                    c.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                continue;
            }
            let mtime =
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(st.st_mtime.max(0) as u64);
            if now.duration_since(mtime).unwrap_or_default() < age {
                continue;
            }
            // SAFETY: as above; unlinkat removes a link itself.
            if unsafe { libc::unlinkat(self.dir.as_raw_fd(), c.as_ptr(), 0) } == 0 {
                removed += 1;
            }
        }
        removed
    }

    fn sweep(&self, age: std::time::Duration) -> usize {
        let root = self.root_path.as_path();
        let Ok(rd) = std::fs::read_dir(root) else {
            return 0;
        };
        let now = std::time::SystemTime::now();
        let mut removed = self.sweep_temporaries(TMP_AGE.min(age));
        for e in rd.take(MAX_SWEEP).flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name == self.build || !build_name(&name) {
                continue;
            }
            let Ok(c) = cstr(&name) else { continue };
            // a link or a file there fails O_DIRECTORY | O_NOFOLLOW and is left alone
            let Ok(sub) = open_dir(Some(&self.root), &c, false) else {
                continue;
            };
            // SAFETY: an all-zero stat is a valid out-parameter; `sub` is a descriptor we own.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: as above.
            if unsafe { libc::fstat(sub.as_raw_fd(), &mut st) } != 0 {
                continue;
            }
            let mtime =
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(st.st_mtime.max(0) as u64);
            if now.duration_since(mtime).unwrap_or_default() < age {
                continue;
            }
            // appends to a pack leave its directory's mtime alone: a pack written within `age`
            // keeps the directory
            let Ok(pc) = cstr(PACK) else { continue };
            // SAFETY: an all-zero stat is a valid out-parameter.
            let mut ps: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: a NUL-terminated name under a directory descriptor we own, never following
            // a link.
            if unsafe {
                libc::fstatat(
                    sub.as_raw_fd(),
                    pc.as_ptr(),
                    &mut ps,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0
            {
                let pm = std::time::UNIX_EPOCH
                    + std::time::Duration::from_secs(ps.st_mtime.max(0) as u64);
                if now.duration_since(pm).unwrap_or_default() < age {
                    continue;
                }
            }
            if let Ok(files) = std::fs::read_dir(root.join(&name)) {
                for f in files.take(MAX_SWEEP).flatten() {
                    let Some(fname) = f.file_name().to_str().map(str::to_owned) else {
                        continue;
                    };
                    if !ours(&fname) {
                        continue;
                    }
                    let Ok(fc) = cstr(&fname) else { continue };
                    // SAFETY: a NUL-terminated name under a directory descriptor we own; unlinkat
                    // removes a link itself.
                    if unsafe { libc::unlinkat(sub.as_raw_fd(), fc.as_ptr(), 0) } == 0 {
                        removed += 1;
                    }
                }
            }
            // SAFETY: as above; fails (and keeps it) unless empty.
            unsafe { libc::unlinkat(self.root.as_raw_fd(), c.as_ptr(), libc::AT_REMOVEDIR) };
        }
        removed
    }
}

/// The identity of the binary image holding code address `addr` (its Mach-O LC_UUID; the linker
/// derives it from the image's contents, so a change to any code the image links changes it). None
/// elsewhere, for an address no image holds, or without one.
pub fn image_build_id(addr: usize) -> Option<[u8; 16]> {
    #[cfg(target_os = "macos")]
    {
        const MH_MAGIC_64: u32 = 0xfeed_facf;
        const LC_UUID: u32 = 0x1b;
        // SAFETY: an all-zero Dl_info is a valid out-parameter.
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: dladdr only reads the loader's tables for `addr`.
        if unsafe { libc::dladdr(addr as *const libc::c_void, &mut info) } == 0
            || info.dli_fbase.is_null()
        {
            return None;
        }
        let base = info.dli_fbase as *const u8;
        // SAFETY: dli_fbase is the loaded image's Mach-O header, mapped readable for the image's
        // lifetime (it holds `addr`); the header is 32 bytes, its load commands follow it and
        // span `sizeofcmds` bytes, all inside the mapped header segment.
        unsafe {
            let rd = |off: usize| (base.add(off) as *const u32).read_unaligned();
            if rd(0) != MH_MAGIC_64 {
                return None;
            }
            let (ncmds, sizeofcmds) = (rd(16) as usize, rd(20) as usize);
            let mut off = 32usize;
            let end = 32 + sizeofcmds;
            for _ in 0..ncmds.min(4096) {
                if off + 8 > end {
                    return None;
                }
                let (cmd, size) = (rd(off), rd(off + 4) as usize);
                if cmd == LC_UUID && size >= 24 && off + 24 <= end {
                    let mut u = [0u8; 16];
                    std::ptr::copy_nonoverlapping(base.add(off + 8), u.as_mut_ptr(), 16);
                    return Some(u);
                }
                if size < 8 {
                    return None;
                }
                off += size;
            }
            None
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = addr;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    static C: Counters = Counters::new();
    const SECRET: [u8; 32] = [7; 32];

    #[test]
    fn queued_puts_reach_the_disk_in_the_background() {
        static Q: Counters = Counters::new();
        let d = tmp("async");
        let c: &'static DiskCache =
            Box::leak(Box::new(DiskCache::open(&d, b"", SECRET, &Q).unwrap()));
        let keys: Vec<Key> = (0..40u8).map(|i| entry_key(b"b", b"o", &[i])).collect();
        for (i, k) in keys.iter().enumerate() {
            assert!(c.put_async(*k, vec![i as u8; 1000 + i]));
        }
        assert!(!c.put_async(keys[0], vec![0; MAX_PAYLOAD + 1]), "too big");
        let t0 = std::time::Instant::now();
        while Q.snapshot().cache_writes < 40 {
            assert!(
                t0.elapsed().as_secs() < 30,
                "the writer stalled: {:?}",
                Q.snapshot()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(
                c.get(k, |p| Some(p.to_vec())),
                Some(vec![i as u8; 1000 + i])
            );
        }
        let s = Q.snapshot();
        assert_eq!((s.cache_write_errors, s.cache_write_drops), (0, 0));
        assert_eq!(
            c.writer.q.lock().unwrap().bytes,
            0,
            "the queue's bytes drain to zero"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    fn val(c: &DiskCache, k: &Key) -> Option<Vec<u8>> {
        c.get(k, |p| Some(p.to_vec()))
    }

    /// A cache with its pack on in a fresh root (build 05050505), the pack holding `bytes` first.
    fn packed(
        name: &str,
        cap: u64,
        bytes: Option<&[u8]>,
        counters: &'static Counters,
    ) -> (DiskCache, std::path::PathBuf) {
        let root = tmp(name);
        let mut c = DiskCache::open(&root, &[5; 4], SECRET, counters).unwrap();
        let pack = root.join("05050505").join(PACK);
        if let Some(b) = bytes {
            std::fs::write(&pack, b).unwrap();
        }
        c.enable_pack_capped(cap).unwrap();
        (c, pack)
    }

    fn reopen(pack: &Path, cap: u64, counters: &'static Counters) -> DiskCache {
        let root = pack.parent().and_then(Path::parent).unwrap();
        let mut c = DiskCache::open(root, &[5; 4], SECRET, counters).unwrap();
        c.enable_pack_capped(cap).unwrap();
        c
    }

    fn len(p: &Path) -> usize {
        std::fs::metadata(p).unwrap().len() as usize
    }

    #[test]
    fn pack_round_trip_newest_record_wins_and_files_still_hit() {
        let root = tmp("pack-rt");
        let mut c = DiskCache::open(&root, &[5; 4], SECRET, &C).unwrap();
        let old = entry_key(b"", b"", b"old");
        assert!(c.put(&old, b"file"));
        c.enable_pack().unwrap();
        let keys: Vec<Key> = (0..50u8).map(|i| entry_key(b"", b"", &[i])).collect();
        let vals: Vec<Vec<u8>> = (0..50u8).map(|i| vec![i; i as usize * 37]).collect();
        for (k, v) in keys.iter().zip(&vals) {
            assert!(c.put(k, v));
        }
        let dir = root.join("05050505");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "the old file and the pack"
        );
        let fresh = reopen(&dir.join(PACK), PACK_CAP, &C);
        for c in [&c, &fresh] {
            assert_eq!(val(c, &old), Some(b"file".to_vec()), "a file from before");
            for (k, v) in keys.iter().zip(&vals) {
                assert_eq!(val(c, k).as_ref(), Some(v));
            }
            assert_eq!(val(c, &entry_key(b"", b"", b"none")), None);
        }
        assert!(c.put(&keys[3], b"newer"));
        assert_eq!(val(&c, &keys[3]), Some(b"newer".to_vec()));
        let fresh = reopen(&dir.join(PACK), PACK_CAP, &C);
        assert_eq!(val(&fresh, &keys[3]), Some(b"newer".to_vec()));
        let mut other = DiskCache::open(&root, &[5; 4], [9; 32], &C).unwrap();
        other.enable_pack().unwrap();
        assert_eq!(val(&other, &keys[0]), None, "another environment's secret");
        let m = std::fs::metadata(dir.join(PACK)).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        assert!(ours(PACK), "a sweep of an old build removes its pack");
    }

    #[test]
    fn pack_torn_tails_are_cut_and_never_read() {
        let k: Vec<Key> = (0..4u8).map(|i| entry_key(b"t", b"", &[i])).collect();
        let v: [&[u8]; 3] = [b"0123456789", &[7; 40], b"tail!"];
        let mut all = Vec::new();
        let mut ends = Vec::new();
        for (key, val) in k.iter().zip(v) {
            all.extend(seal(&SECRET, key, val));
            ends.push(all.len());
        }
        let after = seal(&SECRET, &k[3], b"after").len();
        for n in 0..=all.len() {
            let (c, pack) = packed("pack-torn", PACK_CAP, Some(&all[..n]), &C);
            let want = |i: usize| (n >= ends[i]).then(|| v[i].to_vec());
            for (i, key) in k[..3].iter().enumerate() {
                assert_eq!(val(&c, key), want(i), "{n} bytes: key {i}");
            }
            assert!(c.put(&k[3], b"after"));
            let whole = ends.iter().copied().filter(|&e| e <= n).max().unwrap_or(0);
            assert_eq!(len(&pack), whole + after, "{n} bytes: the torn tail is cut");
            let r = reopen(&pack, PACK_CAP, &C);
            assert_eq!(val(&r, &k[3]), Some(b"after".to_vec()));
            for (i, key) in k[..3].iter().enumerate() {
                assert_eq!(val(&r, key), want(i), "{n} bytes, reopened: key {i}");
            }
        }
    }

    #[test]
    fn pack_flips_lengths_and_tags_fail_closed() {
        static F: Counters = Counters::new();
        let k: Vec<Key> = (0..4u8).map(|i| entry_key(b"f", b"", &[i])).collect();
        let v: Vec<Vec<u8>> = vec![b"one".to_vec(), vec![2; 40], b"three!".to_vec()];
        let all: Vec<u8> = k
            .iter()
            .zip(&v)
            .flat_map(|(k, v)| seal(&SECRET, k, v))
            .collect();
        // every flipped byte: each key reads its own payload or nothing, and puts heal the pack
        for n in 0..all.len() {
            let mut g = all.clone();
            g[n] ^= 0x10;
            let (c, pack) = packed("pack-flip", PACK_CAP, Some(&g), &F);
            for (i, (key, want)) in k.iter().zip(&v).enumerate() {
                let got = val(&c, key);
                assert!(
                    got.is_none() || got.as_ref() == Some(want),
                    "byte {n}: key {i} read {got:?}"
                );
            }
            assert!(c.put(&k[3], b"healed"));
            for (key, want) in k.iter().zip(&v) {
                if val(&c, key).is_none() {
                    assert!(c.put(key, want), "byte {n}: translated again");
                }
            }
            let r = reopen(&pack, PACK_CAP, &F);
            for (i, (key, want)) in k.iter().zip(&v).enumerate() {
                assert_eq!(val(&r, key).as_ref(), Some(want), "byte {n}: key {i}");
            }
            assert_eq!(val(&r, &k[3]), Some(b"healed".to_vec()));
        }
        // a length the file chose: past MAX_PAYLOAD, u32::MAX, past the end of the file
        let first = seal(&SECRET, &k[0], &v[0]).len();
        for bad in [MAX_PAYLOAD as u32 + 1, u32::MAX, all.len() as u32] {
            let mut g = all.clone();
            g[first + 40..first + 44].copy_from_slice(&bad.to_le_bytes());
            let (c, pack) = packed("pack-len", PACK_CAP, Some(&g), &F);
            assert_eq!(val(&c, &k[0]).as_ref(), Some(&v[0]));
            assert_eq!(
                (val(&c, &k[1]), val(&c, &k[2])),
                (None, None),
                "length {bad}"
            );
            assert!(c.put(&k[3], b"x"));
            assert_eq!(
                len(&pack),
                first + seal(&SECRET, &k[3], b"x").len(),
                "length {bad}: cut after the last whole record"
            );
        }
        // a bad tag under a cache that indexed the record: bad, re-appended, then read
        let (c, pack) = packed("pack-tag", PACK_CAP, None, &F);
        assert!(c.put(&k[0], &v[0]));
        let before = F.snapshot().cache_bad;
        {
            use std::os::unix::fs::FileExt;
            let f = std::fs::OpenOptions::new().write(true).open(&pack).unwrap();
            f.write_all_at(b"X", HEADER as u64).unwrap();
        }
        assert_eq!(val(&c, &k[0]), None);
        assert_eq!(F.snapshot().cache_bad, before + 1);
        assert!(c.put(&k[0], &v[0]));
        assert_eq!(val(&c, &k[0]).as_ref(), Some(&v[0]));
    }

    #[test]
    fn pack_links_and_non_files_are_refused() {
        let root = tmp("pack-links");
        let mut c = DiskCache::open(&root, &[5; 4], SECRET, &C).unwrap();
        let dir = root.join("05050505");
        let elsewhere = root.join("elsewhere");
        std::fs::write(&elsewhere, b"").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join(PACK)).unwrap();
        assert!(c.enable_pack().is_err(), "a link to a file");
        std::fs::remove_file(dir.join(PACK)).unwrap();
        std::os::unix::fs::symlink(root.join("nowhere"), dir.join(PACK)).unwrap();
        assert!(c.enable_pack().is_err(), "a dangling link");
        assert!(!root.join("nowhere").exists(), "nothing made at its target");
        std::fs::remove_file(dir.join(PACK)).unwrap();
        std::fs::create_dir(dir.join(PACK)).unwrap();
        assert!(c.enable_pack().is_err(), "a directory");
        std::fs::remove_dir(dir.join(PACK)).unwrap();
        let victim = root.join("victim");
        std::fs::write(&victim, b"precious").unwrap();
        std::fs::hard_link(&victim, dir.join(PACK)).unwrap();
        assert!(c.enable_pack().is_err(), "a hard link");
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert!(c.pack.is_none());
        let k = entry_key(b"l", b"", b"a");
        assert!(c.put(&k, b"file"), "a file per entry");
        assert_eq!(val(&c, &k), Some(b"file".to_vec()));
        // a link planted after the pack opened: appends fail, its target is never written
        let (c, pack) = packed("pack-links2", PACK_CAP, None, &C);
        assert!(c.put(&k, b"packed"));
        let target = pack.parent().unwrap().join("target");
        std::fs::write(&target, b"").unwrap();
        std::fs::remove_file(&pack).unwrap();
        std::os::unix::fs::symlink(&target, &pack).unwrap();
        assert!(!c.put(&entry_key(b"l", b"", b"b"), b"no"));
        assert_eq!(std::fs::read(&target).unwrap(), b"");
        assert_eq!(
            val(&c, &k),
            Some(b"packed".to_vec()),
            "the open pack still reads"
        );
    }

    #[test]
    fn sweep_keeps_another_build_whose_pack_is_in_use() {
        let root = tmp("pack-sweep").join(".vmmate-xlate");
        let mut other = DiskCache::open(&root, &[0xaa; 4], SECRET, &C).unwrap();
        other.enable_pack().unwrap();
        assert!(other.put(&entry_key(b"", b"", b"p"), b"in use"));
        let cur = DiskCache::open(&root, &[0xdd; 4], SECRET, &C).unwrap();
        let age = |p: &Path| {
            let c = CString::new(p.as_os_str().as_bytes()).unwrap();
            let t = libc::timeval {
                tv_sec: 1_000_000_000,
                tv_usec: 0,
            };
            // SAFETY: a NUL-terminated path and two valid timevals.
            assert_eq!(unsafe { libc::utimes(c.as_ptr(), [t, t].as_ptr()) }, 0);
        };
        let dir = root.join("aaaaaaaa");
        age(&dir);
        assert_eq!(
            cur.sweep_other_builds(),
            0,
            "an old directory with a fresh pack"
        );
        assert!(dir.join(PACK).exists());
        age(&dir.join(PACK));
        age(&dir);
        assert_eq!(cur.sweep_other_builds(), 1, "both old: the pack goes");
        assert!(!dir.exists());
    }

    #[test]
    fn pack_rotates_at_the_cap_and_other_appenders_follow() {
        use std::os::unix::fs::MetadataExt;
        let rec = (HEADER + 1000 + TAG) as u64;
        let cap = 3 * rec - 1;
        let (a, pack) = packed("pack-cap", cap, None, &C);
        let b = reopen(&pack, cap, &C);
        let ino = || std::fs::metadata(&pack).unwrap().ino();
        let k: Vec<Key> = (0..6u8).map(|i| entry_key(b"c", b"", &[i])).collect();
        let v = |i: u8| vec![i; 1000];
        assert!(a.put(&k[0], &v(0)) && a.put(&k[1], &v(1)));
        let first = ino();
        assert!(a.put(&k[2], &v(2)), "the third record starts a new pack");
        assert_ne!(ino(), first);
        assert_eq!(len(&pack) as u64, rec);
        assert_eq!((val(&a, &k[0]), val(&a, &k[2])), (None, Some(v(2))));
        assert!(b.put(&k[3], &v(3)), "b follows the new pack");
        assert_eq!(val(&b, &k[2]), Some(v(2)), "and indexes it");
        assert!(
            a.put(&k[4], &v(4)),
            "a learns k3, then the cap starts another"
        );
        assert_eq!(val(&a, &k[3]), None);
        assert!(b.put(&k[5], &v(5)));
        assert_eq!(len(&pack) as u64, 2 * rec);
        let r = reopen(&pack, cap, &C);
        for (i, key) in k.iter().enumerate() {
            let want = (i >= 4).then(|| v(i as u8));
            assert_eq!(val(&r, key), want, "key {i}");
        }
        assert!(!a.put(&k[0], &vec![0; cap as usize]), "over the cap alone");
        assert_eq!(
            len(&pack) as u64,
            2 * rec,
            "refused without starting a new pack"
        );
    }

    #[test]
    fn pack_record_limit_bounds_the_index() {
        use std::os::unix::fs::MetadataExt;
        let key = |i: u32| entry_key(b"r", b"", &i.to_le_bytes());
        let n = PACK_RECORDS as u32 + 3;
        let all: Vec<u8> = (0..n).flat_map(|i| seal(&SECRET, &key(i), b"")).collect();
        let (c, pack) = packed("pack-limit", PACK_CAP, Some(&all), &C);
        assert_eq!(val(&c, &key(0)), Some(vec![]));
        assert_eq!(val(&c, &key(PACK_RECORDS as u32 - 1)), Some(vec![]));
        assert_eq!(val(&c, &key(PACK_RECORDS as u32)), None, "past the limit");
        let first = std::fs::metadata(&pack).unwrap().ino();
        assert!(c.put(&key(n), b"x"));
        assert_ne!(
            std::fs::metadata(&pack).unwrap().ino(),
            first,
            "a full pack is replaced, not cut"
        );
        assert_eq!(len(&pack), seal(&SECRET, &key(n), b"x").len());
    }

    #[test]
    fn queued_puts_land_in_the_pack_in_batches() {
        static Q: Counters = Counters::new();
        let (c, pack) = packed("pack-async", PACK_CAP, None, &Q);
        let c: &'static DiskCache = Box::leak(Box::new(c));
        let keys: Vec<Key> = (0..300u16)
            .map(|i| entry_key(b"q", b"", &i.to_le_bytes()))
            .collect();
        let vals: Vec<Vec<u8>> = (0..300usize).map(|i| vec![i as u8; 20_000 + i]).collect();
        for (k, v) in keys.iter().zip(&vals) {
            assert!(c.put_async(*k, v.clone()));
        }
        let t0 = std::time::Instant::now();
        while Q.snapshot().cache_writes < 300 {
            assert!(
                t0.elapsed().as_secs() < 30,
                "the writer stalled: {:?}",
                Q.snapshot()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for (k, v) in keys.iter().zip(&vals) {
            assert_eq!(val(c, k).as_ref(), Some(v));
        }
        let s = Q.snapshot();
        assert_eq!((s.cache_write_errors, s.cache_write_drops), (0, 0));
        let total: usize = vals.iter().map(|v| HEADER + v.len() + TAG).sum();
        assert_eq!(len(&pack), total);
        assert_eq!(
            std::fs::read_dir(pack.parent().unwrap()).unwrap().count(),
            1,
            "no files"
        );
    }

    fn proc_key(id: u8, i: u16) -> Key {
        entry_key(&[id], b"", &i.to_le_bytes())
    }

    fn proc_val(id: u8, i: u16) -> Vec<u8> {
        vec![id ^ i as u8; 500 + i as usize * 7]
    }

    /// The child of pack_appenders_in_three_processes (does nothing in a plain test run).
    #[test]
    fn pack_child_appender() {
        let (Some(root), Some(id)) = (
            std::env::var_os("MVXL_PACK_ROOT"),
            std::env::var("MVXL_PACK_ID")
                .ok()
                .and_then(|v| v.parse::<u8>().ok()),
        ) else {
            return;
        };
        let mut c = DiskCache::open(Path::new(&root), &[5; 4], SECRET, &C).unwrap();
        c.enable_pack().unwrap();
        for i in 0..400 {
            assert!(c.put(&proc_key(id, i), &proc_val(id, i)));
        }
    }

    #[test]
    fn pack_appenders_in_three_processes() {
        let root = tmp("pack-procs");
        let exe = std::env::current_exe().unwrap();
        let kids: Vec<_> = (1..=2u8)
            .map(|id| {
                std::process::Command::new(&exe)
                    .args([
                        "cache::tests::pack_child_appender",
                        "--exact",
                        "--test-threads=1",
                    ])
                    .env("MVXL_PACK_ROOT", &root)
                    .env("MVXL_PACK_ID", id.to_string())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let mut c = DiskCache::open(&root, &[5; 4], SECRET, &C).unwrap();
        c.enable_pack().unwrap();
        for i in 0..400 {
            assert!(c.put(&proc_key(0, i), &proc_val(0, i)));
        }
        for mut kid in kids {
            assert!(kid.wait().unwrap().success());
        }
        let pack = root.join("05050505").join(PACK);
        let r = reopen(&pack, PACK_CAP, &C);
        let mut total = 0;
        for id in 0..3 {
            for i in 0..400 {
                assert_eq!(val(&r, &proc_key(id, i)), Some(proc_val(id, i)), "{id}/{i}");
                total += HEADER + proc_val(id, i).len() + TAG;
            }
        }
        assert_eq!(len(&pack), total, "every record once, none torn");
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mvxl-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn seal_unseal_and_every_refusal() {
        let k = entry_key(b"build", b"opts", b"bytecode");
        assert_ne!(
            k,
            entry_key(b"build", b"opt", b"sbytecode"),
            "parts are framed"
        );
        let f = seal(&SECRET, &k, b"payload");
        assert_eq!(unseal(&SECRET, &k, &f), Ok(&b"payload"[..]));
        assert_eq!(unseal(&[8; 32], &k, &f), Err(Refusal::Tag));
        assert_eq!(unseal(&SECRET, &[0; 32], &f), Err(Refusal::Key));
        assert_eq!(unseal(&SECRET, &k, &f[..f.len() - 1]), Err(Refusal::Length));
        assert_eq!(unseal(&SECRET, &k, &f[..10]), Err(Refusal::Short));
        let mut g = f.clone();
        g[0] ^= 1;
        assert_eq!(unseal(&SECRET, &k, &g), Err(Refusal::Magic));
        let mut g = f.clone();
        g[4] = 2;
        assert_eq!(unseal(&SECRET, &k, &g), Err(Refusal::Version));
        let mut g = f.clone();
        g[45] ^= 1;
        assert_eq!(unseal(&SECRET, &k, &g), Err(Refusal::Tag));
        // every truncation and every single-byte flip is refused, never a panic
        for n in 0..f.len() {
            assert!(unseal(&SECRET, &k, &f[..n]).is_err());
            let mut g = f.clone();
            g[n] ^= 0x80;
            assert!(unseal(&SECRET, &k, &g).is_err());
        }
    }

    #[test]
    fn derive_secret_takes_64_hex_digits_only() {
        let a = derive_secret(&"5eed".repeat(16)).unwrap();
        assert_eq!(derive_secret(&"5EED".repeat(16)), Some(a));
        assert_ne!(derive_secret(&"5eee".repeat(16)), Some(a));
        assert_ne!(
            &a[..],
            &[0x5e, 0xed].repeat(16)[..],
            "derived, not the raw secret"
        );
        for bad in [
            "",
            "5eed",
            &"5eed".repeat(17),
            &"5eeg".repeat(16),
            &"é".repeat(32),
        ] {
            assert_eq!(derive_secret(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn disk_round_trip_misses_and_refusals() {
        let root = tmp("rt").join(".vmmate-xlate");
        let c = DiskCache::open(&root, &[1, 2, 3, 4], SECRET, &C).unwrap();
        let k = entry_key(b"b", b"o", b"x");
        assert_eq!(c.get(&k, |p| Some(p.to_vec())), None);
        assert!(c.put(&k, b"msl"));
        assert_eq!(c.get(&k, |p| Some(p.to_vec())), Some(b"msl".to_vec()));
        assert_eq!(
            c.get(&k, |_| None::<()>),
            None,
            "a record refused by decode"
        );
        let dir = root.join("01020304");
        let m = std::fs::metadata(&dir).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o700);
        // another environment's secret
        let other = DiskCache::open(&root, &[1, 2, 3, 4], [9; 32], &C).unwrap();
        assert_eq!(other.get(&k, |p| Some(p.to_vec())), None);
        // a renamed file
        let k2 = entry_key(b"b", b"o", b"y");
        std::fs::copy(dir.join(hex(&k)), dir.join(hex(&k2))).unwrap();
        assert_eq!(c.get(&k2, |p| Some(p.to_vec())), None);
        // an oversize file and a directory are refused without reading them
        let k3 = entry_key(b"b", b"o", b"z");
        let f = std::fs::File::create(dir.join(hex(&k3))).unwrap();
        f.set_len((HEADER + MAX_PAYLOAD + TAG + 1) as u64).unwrap();
        assert_eq!(c.get(&k3, |p| Some(p.to_vec())), None);
        assert!(!c.put(&k3, &vec![0; MAX_PAYLOAD + 1]));
        let k4 = entry_key(b"b", b"o", b"w");
        std::fs::create_dir(dir.join(hex(&k4))).unwrap();
        assert_eq!(c.get(&k4, |p| Some(p.to_vec())), None);
        assert!(!c.put(&k4, b"x"), "a directory in the way is not replaced");
        let tmps = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .count();
        assert_eq!(tmps, 0, "no temporaries left behind");
    }

    #[test]
    fn planted_links_are_never_followed() {
        let base = tmp("links");
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        // the root a link
        let root = base.join("root");
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        assert!(DiskCache::open(&root, &[1; 4], SECRET, &C).is_err());
        // the build directory a link
        let root = base.join("root2");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("01010101")).unwrap();
        assert!(DiskCache::open(&root, &[1; 4], SECRET, &C).is_err());
        // a file a link to a valid file elsewhere
        let root = base.join("root3");
        let c = DiskCache::open(&root, &[1; 4], SECRET, &C).unwrap();
        let k = entry_key(b"", b"", b"a");
        std::fs::write(elsewhere.join("f"), seal(&SECRET, &k, b"planted")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("f"), root.join("01010101").join(hex(&k)))
            .unwrap();
        assert_eq!(c.get(&k, |p| Some(p.to_vec())), None);
        // a put replaces the link itself, not its target
        assert!(c.put(&k, b"ours"));
        assert_eq!(c.get(&k, |p| Some(p.to_vec())), Some(b"ours".to_vec()));
        assert_eq!(
            unseal(&SECRET, &k, &std::fs::read(elsewhere.join("f")).unwrap()),
            Ok(&b"planted"[..])
        );
        assert!(c.get(&k, |p| Some(p.to_vec())).is_some());
    }

    #[test]
    fn sweep_removes_old_other_builds_only() {
        let base = tmp("sweep");
        let root = base.join(".vmmate-xlate");
        let old = DiskCache::open(&root, &[0xaa; 4], SECRET, &C).unwrap();
        let k = entry_key(b"", b"", b"s");
        assert!(old.put(&k, b"old"));
        std::fs::write(root.join("aaaaaaaa").join("keep.txt"), b"not ours").unwrap();
        let _young = DiskCache::open(&root, &[0xbb; 4], SECRET, &C).unwrap();
        let outside = base.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join(hex(&k)), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("cccccccc")).unwrap();
        let cur = DiskCache::open(&root, &[0xdd; 4], SECRET, &C).unwrap();
        assert!(cur.put(&k, b"cur"));
        std::fs::write(root.join("dddddddd").join(".tmp-1-2-crashed"), b"partial").unwrap();
        assert_eq!(
            cur.sweep_other_builds(),
            0,
            "nothing is a day (or an hour) old"
        );
        assert!(root.join("dddddddd").join(".tmp-1-2-crashed").exists());
        assert_eq!(
            cur.sweep(std::time::Duration::ZERO),
            2,
            "the old file and the temporary"
        );
        assert!(!root.join("dddddddd").join(".tmp-1-2-crashed").exists());
        assert!(!root.join("aaaaaaaa").join(hex(&k)).exists());
        assert!(
            root.join("aaaaaaaa").join("keep.txt").exists(),
            "foreign names stay"
        );
        assert!(
            outside.join(hex(&k)).exists(),
            "a linked directory is not entered"
        );
        assert_eq!(cur.get(&k, |p| Some(p.to_vec())), Some(b"cur".to_vec()));
        assert!(
            !root.join("bbbbbbbb").exists(),
            "an empty old build directory goes"
        );
    }
}
